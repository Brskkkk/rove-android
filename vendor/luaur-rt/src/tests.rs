//! Integration-style unit tests exercising the mlua-style API end to end.

use crate::prelude::*;
// `Arc<AtomicI64>` (rather than `Rc<Cell<i64>>`) so this capturing-closure test
// also compiles under the `send` feature, where `create_function`'s closure
// must be `Send`. Behaviorally identical in the single-threaded default build.
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

#[test]
fn create_function_and_call_from_lua() {
    let lua = Lua::new();
    let add = lua
        .create_function(|_, (a, b): (i64, i64)| Ok(a + b))
        .unwrap();
    lua.globals().set("add", add).unwrap();
    let result: i64 = lua.load("return add(2, 3)").eval().unwrap();
    assert_eq!(result, 5);
}

#[test]
fn capturing_closure_counter() {
    let lua = Lua::new();
    let counter = Arc::new(AtomicI64::new(0));
    let c2 = counter.clone();
    let inc = lua
        .create_function(move |_, ()| Ok(c2.fetch_add(1, Ordering::SeqCst) + 1))
        .unwrap();
    lua.globals().set("inc", inc).unwrap();
    lua.load("inc(); inc(); inc()").exec().unwrap();
    assert_eq!(counter.load(Ordering::SeqCst), 3);
    let last: i64 = lua.load("return inc()").eval().unwrap();
    assert_eq!(last, 4);
    assert_eq!(counter.load(Ordering::SeqCst), 4);
}

#[test]
fn scalar_string_bool_option_round_trips() {
    let lua = Lua::new();

    let i: i64 = lua.load("return 42").eval().unwrap();
    assert_eq!(i, 42);

    let f: f64 = lua.load("return 3.5").eval().unwrap();
    assert_eq!(f, 3.5);

    let s: String = lua.load("return 'hello'").eval().unwrap();
    assert_eq!(s, "hello");

    let b: bool = lua.load("return true").eval().unwrap();
    assert!(b);

    let none: Option<i64> = lua.load("return nil").eval().unwrap();
    assert_eq!(none, None);

    let some: Option<i64> = lua.load("return 7").eval().unwrap();
    assert_eq!(some, Some(7));

    // Round-trip through a Rust function: identity on each type.
    let id_i = lua.create_function(|_, x: i64| Ok(x)).unwrap();
    lua.globals().set("id_i", id_i).unwrap();
    let back: i64 = lua.load("return id_i(123)").eval().unwrap();
    assert_eq!(back, 123);

    let id_s = lua.create_function(|_, x: String| Ok(x)).unwrap();
    lua.globals().set("id_s", id_s).unwrap();
    let back_s: String = lua.load("return id_s('world')").eval().unwrap();
    assert_eq!(back_s, "world");
}

#[test]
fn table_set_get_nested() {
    let lua = Lua::new();
    let t = lua.create_table();
    t.set("a", 1i64).unwrap();
    t.set("b", "two").unwrap();
    let inner = lua.create_table();
    inner.set("x", 10i64).unwrap();
    t.set("inner", inner).unwrap();

    let a: i64 = t.get("a").unwrap();
    assert_eq!(a, 1);
    let b: String = t.get("b").unwrap();
    assert_eq!(b, "two");
    assert!(t.contains_key("a").unwrap());
    assert!(!t.contains_key("missing").unwrap());

    let inner: Table = t.get("inner").unwrap();
    let x: i64 = inner.get("x").unwrap();
    assert_eq!(x, 10);
}

#[test]
fn vec_to_and_from_table() {
    let lua = Lua::new();
    // Vec -> table -> Lua, summed in Lua, back to Rust.
    let v = vec![1i64, 2, 3, 4];
    lua.globals().set("nums", v.clone()).unwrap();
    let len: i64 = lua.load("return #nums").eval().unwrap();
    assert_eq!(len, 4);
    let sum: i64 = lua
        .load("local s = 0; for _, n in ipairs(nums) do s = s + n end; return s")
        .eval()
        .unwrap();
    assert_eq!(sum, 10);

    // Lua sequence -> Rust Vec.
    let back: Vec<i64> = lua.load("return {10, 20, 30}").eval().unwrap();
    assert_eq!(back, vec![10, 20, 30]);
}

#[test]
fn table_pairs_iteration() {
    let lua = Lua::new();
    let t = lua.create_table();
    t.set("a", 1i64).unwrap();
    t.set("b", 2i64).unwrap();
    t.set("c", 3i64).unwrap();
    let mut sum = 0i64;
    let mut keys = Vec::new();
    for pair in t.pairs::<String, i64>() {
        let (k, v) = pair.unwrap();
        keys.push(k);
        sum += v;
    }
    keys.sort();
    assert_eq!(keys, vec!["a", "b", "c"]);
    assert_eq!(sum, 6);
}

#[test]
fn call_lua_function_from_rust() {
    let lua = Lua::new();
    let doubler: Function = lua
        .load("return function(x) return x * 2 end")
        .eval()
        .unwrap();
    let r: i64 = doubler.call(21i64).unwrap();
    assert_eq!(r, 42);
}

#[test]
fn rust_error_is_catchable_by_lua_pcall() {
    let lua = Lua::new();
    let boom = lua
        .create_function(|_, ()| -> Result<()> { Err(Error::runtime("kaboom")) })
        .unwrap();
    lua.globals().set("boom", boom).unwrap();
    // pcall should catch the error and report ok=false plus the message.
    let msg: String = lua
        .load("local ok, err = pcall(boom); assert(not ok); return tostring(err)")
        .eval()
        .unwrap();
    assert!(
        msg.contains("kaboom"),
        "expected message to contain kaboom: {msg}"
    );
}

#[test]
fn lua_error_call_surfaces_as_err() {
    let lua = Lua::new();
    let err = lua.load("error('boom')").exec().unwrap_err();
    let text = err.to_string();
    assert!(text.contains("boom"), "error should mention boom: {text}");
}

#[test]
fn rust_panic_in_closure_becomes_lua_error_not_abort() {
    let lua = Lua::new();
    let panicky = lua
        .create_function(|_, ()| -> Result<()> {
            panic!("intentional panic from rust callback");
        })
        .unwrap();
    lua.globals().set("panicky", panicky).unwrap();
    // The panic must be caught and converted to a catchable Lua error — the
    // process must NOT abort.
    let caught: String = lua
        .load("local ok, err = pcall(panicky); assert(not ok); return tostring(err)")
        .eval()
        .unwrap();
    assert!(
        caught.contains("intentional panic"),
        "panic message should surface: {caught}"
    );

    // And calling it directly (no pcall) surfaces as Err on the Rust side.
    let direct = lua.load("panicky()").exec();
    assert!(direct.is_err());
}

// --- UserData ------------------------------------------------------------

struct Vec2 {
    x: f64,
    y: f64,
}

impl UserData for Vec2 {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("magnitude", |_, this, ()| {
            Ok((this.x * this.x + this.y * this.y).sqrt())
        });
        methods.add_method("get_x", |_, this, ()| Ok(this.x));
        methods.add_method_mut("scale", |_, this, factor: f64| {
            this.x *= factor;
            this.y *= factor;
            Ok(())
        });
        // __add meta-method: returns the component-wise sum's magnitude (we
        // can't easily return a fresh Vec2 userdata from here without a
        // constructor, so we return a number to keep the test self-contained).
        methods.add_meta_method("__add", |_, this, other: f64| Ok(this.x + this.y + other));
    }
}

#[test]
fn userdata_method_from_lua() {
    let lua = Lua::new();
    let v = lua.create_userdata(Vec2 { x: 3.0, y: 4.0 }).unwrap();
    lua.globals().set("v", v).unwrap();

    let mag: f64 = lua.load("return v:magnitude()").eval().unwrap();
    assert!((mag - 5.0).abs() < 1e-9, "magnitude should be 5, got {mag}");

    let x: f64 = lua.load("return v:get_x()").eval().unwrap();
    assert_eq!(x, 3.0);
}

#[test]
fn userdata_method_mut_from_lua() {
    let lua = Lua::new();
    let v = lua.create_userdata(Vec2 { x: 3.0, y: 4.0 }).unwrap();
    lua.globals().set("v", v).unwrap();
    let mag: f64 = lua.load("v:scale(2); return v:magnitude()").eval().unwrap();
    assert!(
        (mag - 10.0).abs() < 1e-9,
        "scaled magnitude should be 10, got {mag}"
    );
}

#[test]
fn userdata_meta_method_add() {
    let lua = Lua::new();
    let v = lua.create_userdata(Vec2 { x: 3.0, y: 4.0 }).unwrap();
    lua.globals().set("v", v).unwrap();
    // v + 10 -> __add(v, 10) -> 3 + 4 + 10 = 17
    let r: f64 = lua.load("return v + 10").eval().unwrap();
    assert_eq!(r, 17.0);
}

#[test]
fn variadic_args() {
    let lua = Lua::new();
    let sum = lua
        .create_function(|_, nums: Variadic<i64>| Ok(nums.iter().sum::<i64>()))
        .unwrap();
    lua.globals().set("vsum", sum).unwrap();
    let r: i64 = lua.load("return vsum(1, 2, 3, 4, 5)").eval().unwrap();
    assert_eq!(r, 15);
}

#[test]
fn multiple_return_values_via_tuple() {
    let lua = Lua::new();
    let (a, b, c): (i64, String, bool) = lua.load("return 1, 'two', true").eval().unwrap();
    assert_eq!(a, 1);
    assert_eq!(b, "two");
    assert!(c);
}

#[test]
fn integer_range_check_rejects_overflow() {
    let lua = Lua::new();
    // u8 from a number larger than 255 should fail conversion.
    let id_u8 = lua.create_function(|_, x: u8| Ok(x)).unwrap();
    lua.globals().set("id_u8", id_u8).unwrap();
    let err = lua.load("return id_u8(300)").exec();
    assert!(err.is_err(), "u8 conversion from 300 must error");
}

// ---------------------------------------------------------------------------
// Per-VM thread-local cleanup on drop. Each per-VM map (interrupt closure,
// memory control, compiler, serde sentinels) is keyed by the state/global
// pointer; before this was wired into `LuaInner::drop`, an entry leaked one
// slot per state created (and the serde sentinel — holding a `Table` handle —
// additionally pinned the whole VM alive and aborted at thread-local teardown).
// These tests assert the maps return to their prior size after the states drop.
// Delta-based so they're robust to any states other tests leave live.
// ---------------------------------------------------------------------------

#[test]
fn interrupt_map_does_not_leak_across_dropped_states() {
    let before = crate::interrupt::interrupts_len();
    for _ in 0..20 {
        let lua = Lua::new();
        lua.set_interrupt(|_| Ok(crate::interrupt::VmState::Continue));
        // drop without remove_interrupt -> before the fix this leaked an entry
    }
    assert_eq!(
        crate::interrupt::interrupts_len(),
        before,
        "interrupt map leaked entries after dropping states"
    );
}

#[test]
fn memory_control_map_does_not_leak_across_dropped_states() {
    let before = crate::memory::memory_controls_len();
    for _ in 0..20 {
        let lua = Lua::new();
        lua.set_memory_limit(1 << 20).unwrap();
    }
    assert_eq!(
        crate::memory::memory_controls_len(),
        before,
        "memory-control map leaked entries after dropping states"
    );
}

#[test]
fn compiler_map_does_not_leak_across_dropped_states() {
    let before = crate::luau_ext::vm_compilers_len();
    for _ in 0..20 {
        let lua = Lua::new();
        lua.set_compiler(crate::compiler::Compiler::new());
    }
    assert_eq!(
        crate::luau_ext::vm_compilers_len(),
        before,
        "compiler map leaked entries after dropping states"
    );
}

#[test]
fn sandbox_saved_globals_do_not_pin_dropped_states() {
    // Sandbox WITHOUT unsandboxing, then drop. Before the fix the saved-globals
    // Table pinned the VM (state never closed); now it lives in the registry and
    // is freed with the state, so the drop actually runs. We can't observe the
    // (now absent) leak directly here, but this must not abort or hang.
    for _ in 0..20 {
        let lua = Lua::new();
        lua.sandbox(true).unwrap();
    }
    // A sandbox round-trip on a fresh state still works after the refactor.
    let lua = Lua::new();
    lua.sandbox(true).unwrap();
    lua.sandbox(false).unwrap();
    lua.globals().set("x", 1).unwrap();
    assert_eq!(lua.globals().get::<i64>("x").unwrap(), 1);
}

#[cfg(feature = "serde")]
#[test]
fn serde_sentinels_do_not_leak_or_pin_dropped_states() {
    use crate::serde::LuaSerdeExt;
    let before = crate::serde::sentinels_len();
    for _ in 0..20 {
        let lua = Lua::new();
        // Touch the null + array-metatable sentinels, then drop the state.
        let _ = lua.null();
        let v: Value = lua.to_value(&vec![1, 2, 3]).unwrap();
        let _back: Vec<i64> = lua.from_value(v).unwrap();
    }
    assert_eq!(
        crate::serde::sentinels_len(),
        before,
        "serde sentinel map leaked entries after dropping states (the state was \
         pinned by the cached Table handle, so LuaInner::drop never ran)"
    );
}

// ---------------------------------------------------------------------------
// Multi-value collection must reserve stack headroom. `value_from_stack`
// duplicates each reference-typed value onto the stack (lua_pushvalue) before
// popping it into a registry ref; after a LUA_MULTRET call, ~LUA_MINSTACK
// results fill the C frame exactly to `ci->top`, so the duplicating push
// overruns the frame (api_incr_top assert in lua_pushvalue) unless the
// collection loop reserves headroom first. Found by the `run` fuzzer:
// `local t={a=1}; return <~20 values including t>`. C++ Luau is unaffected (it
// has no such Rust result-collection wrapper).
// ---------------------------------------------------------------------------

#[test]
fn function_call_collects_many_reference_returns() {
    let lua = Lua::new();
    // 25 reference-typed return values (the same table), above the ~20 threshold.
    let src = format!("local a = {{}}\nreturn {}", vec!["a"; 25].join(","));
    let f = lua.load(&src).into_function().unwrap();
    let r: Variadic<Value> = f.call(()).unwrap();
    assert_eq!(r.len(), 25, "all 25 reference results must be collected");
}

#[test]
fn chunk_eval_collects_many_reference_returns() {
    let lua = Lua::new();
    let src = format!("local a = {{}}\nreturn {}", vec!["a"; 25].join(","));
    let r: Variadic<Value> = lua.load(&src).eval().unwrap();
    assert_eq!(r.len(), 25);
}

#[test]
fn callback_receives_many_reference_args() {
    // A C-function frame is guaranteed LUA_MINSTACK headroom above its args, so
    // collect_args' duplicating reads are safe even for many reference args —
    // this asserts that (a regression guard for the convention).
    let lua = Lua::new();
    let f = lua
        .create_function(|_, args: Variadic<Value>| Ok(args.len() as i64))
        .unwrap();
    lua.globals().set("count", f).unwrap();
    let src = format!("local a = {{}}\nreturn count({})", vec!["a"; 30].join(","));
    let n: i64 = lua.load(&src).eval().unwrap();
    assert_eq!(n, 30);
}

// Compiling unary minus on an integer literal must not overflow-panic. The
// compiler negates an integer constant via two's complement (`~v + 1`), which
// MUST wrap: `-0i` gives `~0 + 1 == 0`, and `-<i64::MIN>i` wraps back to i64::MIN
// — a checked `+ 1` panicked on both under overflow-checks. Found by the compile
// fuzzer; C++ Luau compiles these cleanly.
#[test]
fn negate_integer_literal_zero_does_not_overflow() {
    let lua = Lua::new();
    // `-0i`: the compiler negates the integer constant via `~0 + 1`, which must
    // WRAP to 0; a checked `+ 1` panicked here under overflow-checks (found by the
    // compile fuzzer). C++ Luau compiles it cleanly.
    assert!(lua.load("return -0i").into_function().is_ok());
    // Sanity: other integer-literal negations still compile.
    assert!(lua.load("return -1i").into_function().is_ok());
    assert!(lua.load("return 0i").into_function().is_ok());
}

#[test]
fn distinct_userdata_types_get_distinct_metatables() {
    // Regression: a `static` inside `fn ud_type_key<T>()` is NOT monomorphized
    // per `T` in Rust, so every type previously shared the first type's
    // metatable. Keyed by `TypeId` now.
    use crate::{UserData, UserDataFields, UserDataMethods};
    struct MetaOnly;
    impl UserData for MetaOnly {
        fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
            f.add_meta_field("__type", "MetaOnly");
            f.add_meta_field_with("__index", |lua| {
                lua.create_function(|_, (_ud, key): (crate::AnyUserData, String)| Ok(format!("meta:{key}")))
            });
        }
    }
    struct WithMethods;
    impl UserData for WithMethods {
        fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
            m.add_method("tag", |_, _this: &Self, ()| Ok("methods"));
            m.add_meta_method("__tostring", |_, _this: &Self, ()| Ok("WithMethods!"));
        }
    }
    let lua = Lua::new();
    let a = lua.create_userdata(MetaOnly).unwrap();
    let b = lua.create_userdata(WithMethods).unwrap();
    lua.globals().set("a", a).unwrap();
    lua.globals().set("b", b).unwrap();
    let (x, y, z): (String, String, String) = lua
        .load("return a.hello, tostring(b), b:tag()")
        .eval()
        .unwrap();
    assert_eq!((x.as_str(), y.as_str(), z.as_str()), ("meta:hello", "WithMethods!", "methods"));
}

#[test]
fn coroutine_error_does_not_leak_parent_stack() {
    let lua = Lua::new();
    let state = lua.state();
    let initial = unsafe { crate::sys::lua_gettop(state) };
    for _ in 0..4500 {
        let f = lua.load("return function(...) local a,b,c = ...; error('fail') end")
            .eval::<crate::Function>().unwrap();
        let thread = lua.create_thread(f).unwrap();
        let err = thread.resume::<()>((1, 2, 3)).unwrap_err();
        assert!(err.to_string().contains("fail"), "{err}");
        assert_eq!(unsafe { crate::sys::lua_gettop(state) }, initial);
    }
}

#[test]
fn coroutine_resume_error_preserves_parent_stack() {
    let lua = Lua::new();
    let state = lua.state();
    let initial = unsafe { crate::sys::lua_gettop(state) };
    for _ in 0..100 {
        let f = lua.load("return function(...) local a,b,c = ...; coroutine.yield(); return a,b,c end")
            .eval::<crate::Function>().unwrap();
        let thread = lua.create_thread(f).unwrap();
        thread.resume::<()>((1, 2, 3)).unwrap();
        let err = thread.resume_error::<()>("injected").unwrap_err();
        assert!(err.to_string().contains("injected"), "{err}");
        assert_eq!(unsafe { crate::sys::lua_gettop(state) }, initial);
    }
}

#[cfg(feature = "async")]
#[test]
fn async_coroutine_error_does_not_leak_parent_stack() {
    let lua = Lua::new();
    let state = lua.state();
    let initial = unsafe { crate::sys::lua_gettop(state) };
    for _ in 0..100 {
        let f = lua.load("return function(...) local a,b,c = ...; error('async fail') end")
            .eval::<crate::Function>().unwrap();
        let thread = lua.create_thread(f).unwrap();
        let args = crate::MultiValue::from_vec(vec![crate::Value::Integer(1), crate::Value::Integer(2), crate::Value::Integer(3)]);
        assert!(thread.resume_for_async(args).is_err());
        assert_eq!(unsafe { crate::sys::lua_gettop(state) }, initial);
    }
}

#[test]
fn function_info_and_environment_leave_stack_balanced() {
    let lua = Lua::new();
    let f = lua.load("return function() return 42 end").eval::<crate::Function>().unwrap();
    let c = lua.create_function(|_, ()| Ok(())).unwrap();
    let state = lua.state();
    let initial = unsafe { crate::sys::lua_gettop(state) };
    for _ in 0..9000 {
        assert_eq!(f.info().what, "Lua");
        assert_eq!(unsafe { crate::sys::lua_gettop(state) }, initial, "Lua function info leaked");
        assert_eq!(c.info().what, "C");
        assert_eq!(unsafe { crate::sys::lua_gettop(state) }, initial, "C function info leaked");
        let env = f.environment().unwrap();
        assert_eq!(unsafe { crate::sys::lua_gettop(state) }, initial, "function environment leaked");
        assert!(f.set_environment(env).unwrap());
        assert_eq!(unsafe { crate::sys::lua_gettop(state) }, initial, "set_environment leaked");
        assert!(c.environment().is_none());
        assert_eq!(unsafe { crate::sys::lua_gettop(state) }, initial, "C environment leaked");
    }
}

#[test]
fn adapter_operations_leave_stack_balanced() {
    let lua = Lua::new();
    let state = lua.state();
    let top = || unsafe { crate::sys::lua_gettop(state) };
    macro_rules! balanced {
        ($name:literal, $body:expr) => {{
            let before = top();
            $body;
            assert_eq!(top(), before, "stack imbalance after {}", $name);
        }};
    }
    let t = lua.create_table();
    let s = lua.create_string("hello");
    let b = lua.create_buffer(b"data").unwrap();
    let ud = lua.create_userdata(Vec2 { x: 1.0, y: 2.0 }).unwrap();
    let f = lua.load("return function(a) return a end").eval::<crate::Function>().unwrap();
    let bad = lua.load("return function() error('failure') end").eval::<crate::Function>().unwrap();
    let mt = lua.load("return {__index=function() error('read') end, __newindex=function() error('write') end}").eval::<crate::Table>().unwrap();
    let failing = lua.create_table();
    failing.set_metatable(Some(mt)).unwrap();
    lua.set_named_registry_value("audit", &t).unwrap();
    for _ in 0..100 {
        balanced!("globals", { let _ = lua.globals(); });
        balanced!("create table", { let _ = lua.create_table(); });
        balanced!("create string", { let _ = lua.create_string("abc"); });
        balanced!("string bytes", { assert_eq!(s.as_bytes(), b"hello"); });
        balanced!("buffer", { assert_eq!(b.to_vec(), b"data"); });
        balanced!("userdata pointer", { let _ = ud.to_pointer(); });
        balanced!("userdata borrow", { let _ = ud.borrow::<Vec2>().unwrap(); });
        balanced!("userdata metatable", { let _ = ud.get_metatable().unwrap(); });
        balanced!("create and resume coroutine", {
            let co = lua.create_thread(f.clone()).unwrap();
            let result: i64 = co.resume(2).unwrap();
            assert_eq!(result, 2);
        });
        balanced!("table set", t.set("a", 3).unwrap());
        balanced!("table get", assert_eq!(t.get::<i64>("a").unwrap(), 3));
        balanced!("table raw set", t.raw_set(1, 2).unwrap());
        balanced!("table raw get", assert_eq!(t.raw_get::<i64>(1).unwrap(), 2));
        balanced!("table pairs", { let _ = t.pairs::<crate::Value,crate::Value>().collect::<crate::Result<Vec<_>>>().unwrap(); });
        balanced!("named registry", { let _: crate::Table = lua.named_registry_value("audit").unwrap(); });
        balanced!("call success", { let _: i64 = f.call(2).unwrap(); });
        balanced!("call error", assert!(bad.call::<()>(()).is_err()));
        balanced!("table get error", assert!(failing.get::<i64>("x").is_err()));
        balanced!("table set error", assert!(failing.set("x", 1).is_err()));
        balanced!("invalid syntax", assert!(lua.load("local function !").into_function().is_err()));
        balanced!("function info", { let _ = f.info(); });
        balanced!("function environment", { let _ = f.environment(); });
    }
}

#[test]
fn adapter_stack_balanced_inside_coroutine_callbacks() {
    let lua = Lua::new();
    let callback = lua.create_function(|lua, ()| {
        let state = lua.state();
        let top = || unsafe { crate::sys::lua_gettop(state) };
        let before = top();
        let f = lua.load("return function(x) return x end").eval::<crate::Function>()?;
        let tab = lua.create_table();
        tab.set("f", f.clone())?;
        let get: crate::Function = tab.get("f")?;
        let _: i64 = get.call(5)?;
        let _ = get.info();
        assert!(get.environment().is_some());
        assert_eq!(top(), before, "stack imbalance inside coroutine callback");
        Ok(())
    }).unwrap();
    lua.globals().set("check_stack", callback).unwrap();
    let script = lua.load("return function() for i=1,200 do check_stack(); coroutine.yield() end end")
        .eval::<crate::Function>().unwrap();
    let thread = lua.create_thread(script).unwrap();
    let initial = unsafe { crate::sys::lua_gettop(lua.state()) };
    for _ in 0..200 {
        thread.resume::<()>(()).unwrap();
        assert_eq!(unsafe { crate::sys::lua_gettop(lua.state()) }, initial);
    }
    thread.resume::<()>(()).unwrap();
    assert_eq!(unsafe { crate::sys::lua_gettop(lua.state()) }, initial);
}

#[test]
fn protected_callback_errors_leave_parent_stack_balanced() {
    let lua = Lua::new();
    let state = lua.state();
    let fail = lua.create_function(|lua, ()| -> crate::Result<()> {
        let f = lua.load("return function() error('nested') end").eval::<crate::Function>()?;
        assert!(f.call::<()>(()).is_err());
        Err(crate::Error::runtime("callback failed"))
    }).unwrap();
    lua.globals().set("failing_callback", fail).unwrap();
    let runner = lua.load("return function() for i=1,100 do local ok = pcall(failing_callback); assert(not ok) end end")
        .eval::<crate::Function>().unwrap();
    let initial = unsafe { crate::sys::lua_gettop(state) };
    for _ in 0..50 {
        let co = lua.create_thread(runner.clone()).unwrap();
        co.resume::<()>(()).unwrap();
        assert_eq!(unsafe { crate::sys::lua_gettop(state) }, initial);
    }
}

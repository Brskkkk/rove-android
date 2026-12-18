//! Backend-parity tests: run once normally (`RUSTUDIO_VM=mlua`) and once with
//! `RUSTUDIO_VM=luaur` (see `.github/workflows/agent-check.yml`).

use std::ffi::c_int;

use rustudio_vm as mlua;
use mlua::{
    ffi, AnyUserData, Backend, ChunkMode, Compiler, Error, FromLua, Function, Lua, MultiValue,
    Result, Table, Thread, UserData, UserDataFields, UserDataMethods, Value, Variadic,
};

#[test]
fn selected_backend_runs_source_and_compiler_roundtrip() {
    let lua = Lua::new();
    assert_eq!(lua.backend(), mlua::default_backend());

    let v: i64 = lua.load("local s = 0 for i = 1, 10 do s += i end return s").eval().unwrap();
    assert_eq!(v, 55);

    lua.set_compiler(
        Compiler::for_backend(lua.backend())
            .set_optimization_level(1)
            .set_debug_level(1)
            .set_vector_ctor("Vector3.new")
            .set_vector_type("Vector3")
            .set_mutable_globals(["game", "workspace"]),
    );
    let bytes = Compiler::for_backend(lua.backend())
        .set_optimization_level(1)
        .set_debug_level(1)
        .compile("local a, b = ... return a * 2 + b, `sum={a + b}`")
        .unwrap();
    assert_ne!(bytes.first(), Some(&0));
    let f: Function = lua
        .load(&bytes[..])
        .set_mode(ChunkMode::Binary)
        .set_name("=parity_bin")
        .into_function()
        .unwrap();
    let (n, s): (i64, String) = f.call((21, 5)).unwrap();
    assert_eq!(n, 47);
    assert_eq!(s, "sum=26");
}

#[test]
fn callbacks_tables_and_errors_match() {
    let lua = Lua::new();
    let add = lua
        .create_function(|_, (a, b): (f64, f64)| Ok(a + b))
        .unwrap();
    lua.globals().set("add", add).unwrap();
    let out: f64 = lua.load("return add(2.5, 4)").eval().unwrap();
    assert_eq!(out, 6.5);

    let t = lua.create_table().unwrap();
    t.raw_set("k", 7).unwrap();
    t.raw_push("a").unwrap();
    t.raw_push("b").unwrap();
    assert_eq!(t.raw_len(), 2);
    assert_eq!(t.raw_get::<i64>("k").unwrap(), 7);
    let seq: Vec<String> = t.sequence_values::<String>().collect::<Result<_>>().unwrap();
    assert_eq!(seq, ["a", "b"]);

    let variadic = lua
        .create_function(|_, vs: Variadic<Value>| Ok(vs.len()))
        .unwrap();
    let n: usize = variadic.call((1, "x", true, Value::Nil)).unwrap();
    assert_eq!(n, 4);

    let err = lua.load("error('boom')").exec().unwrap_err();
    assert!(err.to_string().contains("boom"), "{err}");
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Pair([f32; 2]);

impl UserData for Pair {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("x", |_, p| Ok(p.0[0]));
        fields.add_field_method_get("y", |_, p| Ok(p.0[1]));
        fields.add_field_method_set("x", |_, p, v: f32| {
            p.0[0] = v;
            Ok(())
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("sum", |_, p, k: f32| Ok(p.0[0] + p.0[1] + k));
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, p, ()| {
            Ok(format!("Pair({}, {})", p.0[0], p.0[1]))
        });
    }
}

#[test]
fn tiny_foreign_userdata_never_reads_past_its_payload() {
    // `unsafe-sound-abstractions`: a 4-byte C-API tagged userdata has no room
    // for luaur-rt's 16-byte `TypeId` header. Error recovery and AnyUserData
    // downcasts must check tag + payload length before reading any header.
    let lua = Lua::new();
    let mt = lua.create_table().unwrap();
    unsafe {
        lua.exec_raw::<()>(&mt, |l| ffi::lua_setuserdatametatable(l, 70)).unwrap();
    }
    let tiny: AnyUserData = unsafe {
        lua.exec_raw::<AnyUserData>((), |l| {
            let p = ffi::lua_newuserdatataggedwithmetatable(l, 4, 70) as *mut u8;
            for i in 0..4 {
                p.add(i).write(0xAB);
            }
        })
        .unwrap()
    };
    assert!(!tiny.is::<Pair>());
    assert!(tiny.borrow::<Pair>().is_err());
    let boom = lua
        .create_function(|_, _: AnyUserData| -> Result<()> { Err(mlua::Error::runtime("tiny-ud-err")) })
        .unwrap();
    lua.globals().set("tiny", tiny).unwrap();
    lua.globals().set("boom", boom).unwrap();
    let err = lua.load("local ok, e = pcall(boom, tiny) assert(not ok) error(e)").eval::<()>();
    assert!(err.is_err(), "error path must still raise cleanly");
}

#[test]
fn many_userdata_types_keep_distinct_metatables() {
    // `Runtime::new` registers ~60 userdata types in `luaur_rt.ud_mts` before
    // `LEnums` is indexed. Interleave meta-only types (`LEnums` shape: `__index`
    // meta field, no methods) with method+`__tostring` types (`LRandom` shape)
    // across several hash-table resizes and verify no metatable is crossed.
    macro_rules! gen_types {
        ($($m:ident : $n:ident : $label:literal),* $(,)?) => {
            $(
                struct $m;
                impl UserData for $m {
                    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
                        f.add_meta_field("__type", $label);
                        f.add_meta_field_with("__index", |lua| {
                            let label = $label;
                            lua.create_function(move |lua, args: (AnyUserData, String)| {
                                let (_u, k) = args;
                                let t = lua.create_table()?;
                                t.raw_set("Default", format!("{label}:{}", k))?;
                                Ok(t)
                            })
                        });
                    }
                }
                struct $n;
                impl UserData for $n {
                    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
                        m.add_method("ping", |_, _this: &Self, ()| Ok($label));
                        m.add_meta_method("__tostring", |_, _this: &Self, ()| Ok(concat!("ud:", $label)));
                    }
                }
            )*
        };
    }
    gen_types! {
        M0: N0: "T0", M1: N1: "T1", M2: N2: "T2", M3: N3: "T3", M4: N4: "T4",
        M5: N5: "T5", M6: N6: "T6", M7: N7: "T7", M8: N8: "T8", M9: N9: "T9",
        M10: N10: "T10", M11: N11: "T11", M12: N12: "T12", M13: N13: "T13", M14: N14: "T14",
        M15: N15: "T15", M16: N16: "T16", M17: N17: "T17", M18: N18: "T18", M19: N19: "T19",
        M20: N20: "T20", M21: N21: "T21", M22: N22: "T22", M23: N23: "T23", M24: N24: "T24",
        M25: N25: "T25", M26: N26: "T26", M27: N27: "T27", M28: N28: "T28", M29: N29: "T29",
        M30: N30: "T30", M31: N31: "T31", M32: N32: "T32", M33: N33: "T33", M34: N34: "T34",
        M35: N35: "T35", M36: N36: "T36", M37: N37: "T37", M38: N38: "T38", M39: N39: "T39",
    }
    let lua = Lua::new();
    let g = lua.globals();
    macro_rules! check_all {
        ($($m:ident : $n:ident : $label:literal : $var:ident),* $(,)?) => {
            $(
                g.set(stringify!($var), lua.create_userdata($m).unwrap()).unwrap();
                g.set(concat!("N_", stringify!($var)), lua.create_userdata($n).unwrap()).unwrap();
            )*
            $(
                let got: String = lua
                    .load(format!("return {}.Foo.Default", stringify!($var)))
                    .eval()
                    .unwrap_or_else(|e| panic!("{} failed: {e}", stringify!($var)));
                assert_eq!(got, concat!($label, ":Foo"), "type {} got crossed metatable", stringify!($var));
                let s: String = lua.load(format!("return tostring(N_{})", stringify!($var))).eval().unwrap();
                assert_eq!(s, concat!("ud:", $label));
            )*
        };
    }
    check_all! {
        M0: N0: "T0": E0, M1: N1: "T1": E1, M2: N2: "T2": E2, M3: N3: "T3": E3, M4: N4: "T4": E4,
        M5: N5: "T5": E5, M6: N6: "T6": E6, M7: N7: "T7": E7, M8: N8: "T8": E8, M9: N9: "T9": E9,
        M10: N10: "T10": E10, M11: N11: "T11": E11, M12: N12: "T12": E12, M13: N13: "T13": E13, M14: N14: "T14": E14,
        M15: N15: "T15": E15, M16: N16: "T16": E16, M17: N17: "T17": E17, M18: N18: "T18": E18, M19: N19: "T19": E19,
        M20: N20: "T20": E20, M21: N21: "T21": E21, M22: N22: "T22": E22, M23: N23: "T23": E23, M24: N24: "T24": E24,
        M25: N25: "T25": E25, M26: N26: "T26": E26, M27: N27: "T27": E27, M28: N28: "T28": E28, M29: N29: "T29": E29,
        M30: N30: "T30": E30, M31: N31: "T31": E31, M32: N32: "T32": E32, M33: N33: "T33": E33, M34: N34: "T34": E34,
        M35: N35: "T35": E35, M36: N36: "T36": E36, M37: N37: "T37": E37, M38: N38: "T38": E38, M39: N39: "T39": E39,
    }
}

#[test]
fn userdata_meta_field_with_raw_c_closure_ten_upvalues_and_lock() {
    // Exact shape of `LEnums` + `cmeta::wrap_meta` + `cmeta::lock`:
    // `__index` added via `add_meta_field_with`, a raw 10-upvalue C trampoline
    // that pcalls upvalue 1, `__metatable` locked raw on the shared metatable,
    // then a chained `Enum.ComputerCameraMovementMode.Default` read from Lua.
    struct EnumsProbe;
    impl UserData for EnumsProbe {
        fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
            f.add_meta_field("__type", "Enums");
            f.add_meta_field_with("__index", |lua| {
                let inner = lua.create_function(|lua: &Lua, args: (AnyUserData, String)| {
                    let (_u, k) = args;
                    let t = lua.create_table()?;
                    t.raw_set("Default", format!("enum:{}", k))?;
                    Ok(t)
                })?;
                let errtext = lua.create_function(|_, v: Value| Ok(v))?;
                let marker = 0x1234_5678usize;
                unsafe extern "C-unwind" fn tramp(l: *mut ffi::lua_State) -> c_int {
                    unsafe {
                        let m = ffi::lua_touserdata(l, ffi::lua_upvalueindex(4)) as usize;
                        assert_eq!(m, 0x1234_5678);
                        let n = ffi::lua_gettop(l);
                        ffi::lua_pushvalue(l, ffi::lua_upvalueindex(1));
                        ffi::lua_insert(l, 1);
                        if ffi::lua_pcall(l, n, ffi::LUA_MULTRET, 0) != 0 {
                            ffi::lua_error(l);
                        }
                        ffi::lua_gettop(l)
                    }
                }
                unsafe {
                    lua.exec_raw::<Function>(
                        (
                            inner,
                            errtext,
                            false,
                            Value::LightUserData(mlua::LightUserData(marker as *mut std::ffi::c_void)),
                            false,
                            Value::Nil,
                            Value::Nil,
                            Value::Nil,
                            Value::Nil,
                            Value::Nil,
                        ),
                        |l| {
                            ffi::lua_pushcclosurek(l, tramp, std::ptr::null(), 10, None);
                        },
                    )
                }
            });
        }
    }
    let lua = Lua::new();
    let ud = lua.create_userdata(EnumsProbe).unwrap();
    unsafe {
        lua.exec_raw::<()>(ud.clone(), |l| {
            if ffi::lua_getmetatable(l, -1) != 0 {
                ffi::lua_pushstring(l, c"__metatable".as_ptr());
                ffi::lua_pushstring(l, c"The metatable is locked".as_ptr());
                ffi::lua_rawset(l, -3);
            }
            ffi::lua_settop(l, 0);
        })
        .unwrap();
    }
    lua.globals().set("Enum", ud).unwrap();
    // Same compiler configuration as `Runtime::new` (bytecode_cache::compiler_for).
    lua.set_compiler(
        Compiler::for_backend(lua.backend())
            .set_optimization_level(1)
            .set_debug_level(1)
            .set_vector_ctor("Vector3.new")
            .set_vector_type("Vector3")
            .set_mutable_globals(["Game", "Workspace", "_G", "game", "plugin", "script", "shared", "workspace"]),
    );
    let s: String = lua
        .load("return Enum.ComputerCameraMovementMode.Default")
        .eval()
        .unwrap();
    assert_eq!(s, "enum:ComputerCameraMovementMode");

    // `library.luau` is ~1,400 lines (>1,024 constants): GETIMPORT packs three
    // 10-bit constant indices into AUX; verify a large constant pool too.
    let mut big = String::from("local pool = {");
    for i in 0..1300 {
        big.push_str(&format!("\"k{}\",", i));
    }
    big.push_str("}\nlocal _ = #pool\nreturn Enum.ComputerCameraMovementMode.Default");
    let s2: String = lua.load(&big).eval().unwrap();
    assert_eq!(s2, "enum:ComputerCameraMovementMode");
}

#[test]
fn userdata_methods_and_metatable_inside_coroutine() {
    let lua = Lua::new();
    let ud: AnyUserData = lua.create_userdata(Pair([3.0, 4.0])).unwrap();
    lua.globals().set("p", ud.clone()).unwrap();
    // Inside a resumed coroutine, `p:sum(2)` recovers `self` from the Lua stack
    // and `inspect` calls `metatable()` / `set_metatable()` / `to_pointer()`
    // on the active coroutine's stack (not the main thread's).
    let inspect = lua
        .create_function(move |lua: &Lua, u: AnyUserData| {
            let mt = u.metatable()?;
            let ptr = u.to_pointer() as usize;
            if lua.backend() == Backend::Luaur {
                u.set_metatable(Some(mt))?;
            }
            let v = u.borrow::<Pair>()?;
            Ok(format!("{}:{}", v.0[0], ptr != 0))
        })
        .unwrap();
    lua.globals().set("inspect", inspect).unwrap();
    let (sum, tag): (f32, String) = lua
        .load(
            "local co = coroutine.create(function()
                 return p:sum(2), inspect(p)
             end)
             local ok, s, t = coroutine.resume(co)
             assert(ok, s)
             return s, t",
        )
        .eval()
        .unwrap();
    assert_eq!(sum, 9.0);
    assert_eq!(tag, "3:true");
}

#[test]
fn userdata_parts_raw_peek_and_get_or_init_from_ptr() {
    let lua = Lua::new();
    let ud: AnyUserData = lua.create_userdata(Pair([3.0, 4.0])).unwrap();
    lua.globals().set("p", ud.clone()).unwrap();
    let (x, y, s, text): (f32, f32, f32, String) = lua
        .load("p.x = 10 return p.x, p.y, p:sum(1), tostring(p)")
        .eval()
        .unwrap();
    assert_eq!((x, y, s), (10.0, 4.0, 15.0));
    assert_eq!(text, "Pair(10, 4)");

    let mt = ud.metatable().unwrap();
    if lua.backend() == Backend::Luaur {
        let getters: Value = mt.raw_get("__luaur_getters").unwrap();
        let methods: Value = mt.raw_get("__luaur_methods").unwrap();
        assert!(matches!(getters, Value::Table(_)));
        assert!(matches!(methods, Value::Table(_)));
    }

    // Raw C closure: recover &Lua from `l`, peek a Copy userdata, push one back.
    unsafe extern "C-unwind" fn raw_swap(l: *mut ffi::lua_State) -> c_int {
        unsafe {
            let _hook = ffi::enter_raw_hook(l);
            let owned = Lua::get_or_init_from_ptr(l);
            let lua = &owned;
            let Some(p) = lua.peek_userdata_copy::<Pair>(l, 1) else {
                return 0;
            };
            match lua.push_userdata_unref(l, Pair([p.0[1], p.0[0]])) {
                Ok(true) => 1,
                _ => 0,
            }
        }
    }
    let swap: Function = unsafe {
        lua.exec_raw::<Function>((), |l| {
            ffi::lua_pushcclosurek(l, raw_swap, c"swap".as_ptr(), 0, None);
        })
        .unwrap()
    };
    lua.globals().set("swap", swap).unwrap();
    let text: String = lua.load("return tostring(swap(p))").eval().unwrap();
    assert_eq!(text, "Pair(4, 10)");
}

/// mlua's C++ Luau uses `LUAI_MAXCSTACK = 1_000_000` while luaur uses `8_000`;
/// facade pseudo-indices must translate to luaur's space on the luaur path.
#[test]
fn raw_pseudo_indices_route_on_both_backends() {
    let lua = Lua::new();
    unsafe extern "C-unwind" fn up_sum(l: *mut ffi::lua_State) -> c_int {
        unsafe {
            let _hook = ffi::enter_raw_hook(l);
            let a = ffi::lua_tointegerx(l, ffi::lua_upvalueindex(1), std::ptr::null_mut());
            let b = ffi::lua_tointegerx(l, ffi::lua_upvalueindex(2), std::ptr::null_mut());
            ffi::lua_pushinteger(l, a + b);
            1
        }
    }
    let f: Function = unsafe {
        lua.exec_raw::<Function>((), |l| {
            ffi::lua_pushinteger(l, 30);
            ffi::lua_pushinteger(l, 12);
            ffi::lua_pushcclosurek(l, up_sum, c"up_sum".as_ptr(), 2, None);
            ffi::lua_pushinteger(l, 77);
            ffi::lua_rawseti(l, ffi::LUA_REGISTRYINDEX, 777);
        })
        .unwrap()
    };
    assert_eq!(f.call::<i64>(()).unwrap(), 42);
    let (g, r): (i64, i64) = unsafe {
        lua.exec_raw::<(i64, i64)>((), |l| {
            ffi::lua_pushnumber(l, 99.0);
            ffi::lua_setfield(l, ffi::LUA_GLOBALSINDEX, c"rs_pseudo_g".as_ptr());
            ffi::lua_getfield(l, ffi::LUA_GLOBALSINDEX, c"rs_pseudo_g".as_ptr());
            ffi::lua_rawgeti(l, ffi::LUA_REGISTRYINDEX, 777);
        })
        .unwrap()
    };
    assert_eq!((g, r), (99, 77));
}

#[test]
fn tagged_userdata_header_matches_luau() {
    const TAG: c_int = 70;
    let lua = Lua::new();
    let mt = lua.create_table().unwrap();
    mt.raw_set("__type", "TagProbe").unwrap();
    unsafe {
        lua.exec_raw::<()>(&mt, |l| ffi::lua_setuserdatametatable(l, TAG)).unwrap();
        let ok = lua
            .with_raw_state(|l| {
                let data = ffi::lua_newuserdatataggedwithmetatable(l, 48, TAG) as *mut u8;
                for i in 0..48 {
                    data.add(i).write(i as u8);
                }
                let p = data as *const u8;
                let header_ok = *p.sub(13) == TAG as u8
                    && (p.sub(12) as *const i32).read_unaligned() == 48
                    && ffi::lua_userdatatag(l, -1) == TAG
                    && ffi::lua_objlen(l, -1) == 48;
                let back = ffi::lua_touserdatatagged(l, -1, TAG) as *const u8;
                let read_ok = back == p && *back.add(47) == 47;
                ffi::lua_settop(l, 0);
                Ok(header_ok && read_ok)
            })
            .unwrap();
        assert!(ok, "Udata header layout differs on {:?}", lua.backend());
    }
}

#[test]
fn yieldable_c_continuation_matches() {
    // Mirrors cmeta::call_lua / call_cont: a C closure with a continuation calls
    // a Lua function that yields; resuming runs `call_cont` on both backends.
    unsafe extern "C-unwind" fn cont(l: *mut ffi::lua_State, status: c_int) -> c_int {
        unsafe {
            if status != ffi::LUA_OK {
                ffi::lua_error(l);
            }
            ffi::lua_gettop(l)
        }
    }
    unsafe extern "C-unwind" fn call_yieldable(l: *mut ffi::lua_State) -> c_int {
        unsafe {
            // Mirrors cmeta::call_lua: the function to call is at 1 with its
            // arguments after it; on resume `cont` sees only the call's results.
            let n = ffi::lua_gettop(l);
            // Returns C_CALL_YIELD (-1) when it yields (propagated as-is) and
            // runs `cont` itself when the call finishes synchronously.
            ffi::lua_pcallyieldable(l, n - 1, ffi::LUA_MULTRET, 0)
        }
    }

    let lua = Lua::new();
    let f: Function = unsafe {
        lua.exec_raw((), |l| {
            ffi::lua_pushcclosurek(l, call_yieldable, c"call_yieldable".as_ptr(), 0, Some(cont));
        })
        .unwrap()
    };
    lua.globals().set("call_yieldable", f).unwrap();
    let co: Thread = lua
        .load(
            "return coroutine.create(function()
                local a, b = call_yieldable(function() local x = coroutine.yield(10, 20) return x + 1, 99 end)
                return a, b
            end)",
        )
        .eval()
        .unwrap();
    let yielded: MultiValue = co.resume(()).unwrap();
    let ys: Vec<i64> = yielded.into_iter().map(|v| i64::from_lua(v, &lua).unwrap()).collect();
    assert_eq!(ys, [10, 20]);
    let done: MultiValue = co.resume(41).unwrap();
    let ds: Vec<i64> = done.into_iter().map(|v| i64::from_lua(v, &lua).unwrap()).collect();
    assert_eq!(ds, [42, 99]);
    assert_eq!(co.status(), mlua::thread::ThreadStatus::Finished);
}

#[test]
fn thread_state_thread_data_and_interrupt_slot() {
    let lua = Lua::new();
    assert!(!lua.interrupt_slot_ptr().is_null());
    assert!(lua.take_interrupt_proc().is_none());

    lua.set_interrupt(|_| Ok(mlua::VmState::Continue));
    assert!(lua.take_interrupt_proc().is_some());

    let co: Thread = lua.load("return coroutine.create(function() coroutine.yield(1) return 2 end)").eval().unwrap();
    let state = co.state();
    assert!(!state.is_null());
    // Luau's `lua_topointer` returns `gcvalue(o)` (lapi.cpp), and `lua_State`
    // starts with `GCheader`, so a thread's pointer IS its `lua_State*` on both.
    assert_eq!(co.to_pointer() as usize, state as usize);
    lua.set_thread_data(&co, 0x1234usize as *mut std::ffi::c_void);
    assert_eq!(lua.thread_data(&co) as usize, 0x1234);
    lua.with_thread_state(&co, |l| unsafe {
        assert_eq!(ffi::lua_getthreaddata(l) as usize, 0x1234);
        assert_eq!(ffi::interrupt_slot_of(l), lua.interrupt_slot_ptr());
    });

    let one: i64 = co.resume(()).unwrap();
    assert_eq!(one, 1);
    let two: i64 = co.resume(()).unwrap();
    assert_eq!(two, 2);
}

#[test]
fn inspect_stack_and_debug_info_work() {
    let lua = Lua::new();
    let f: Function = lua.load("return function(a) return a + 1 end").eval().unwrap();
    let info = f.info();
    assert_eq!(info.what, "Lua");
    let r: i64 = f.call(9).unwrap();
    assert_eq!(r, 10);
    let _t: Table = lua.create_table().unwrap();
}

#[test]
fn custom_env_safe_imports_and_setfenv_match() {
    let lua = Lua::new();
    let env = lua.create_table().unwrap();
    env.set("answer", 42).unwrap();
    let mt = lua.create_table().unwrap();
    mt.set("__index", lua.globals()).unwrap();
    env.set_metatable(Some(mt)).unwrap();

    // On a main thread whose globals are NOT safeenv, `math.sqrt` / `string.len`
    // inside a custom environment only resolve if `luau_load` sees `env` as the
    // current global table for safe-import resolution (lvmload.cpp:176).
    // Level 1 replaces the running closure's `cl->env` (what LOP_GETGLOBAL reads).
    let f: Function = lua
        .load("local old = getfenv(1) setfenv(1, ... ) return math.sqrt(81) + answer, getfenv(1) == old")
        .into_function()
        .unwrap();
    let (sum, leaked): (f64, bool) = f.call(env.clone()).unwrap();
    assert_eq!(sum, 51.0);
    assert!(!leaked);

    // Level 0 changes the thread's `gt`: chunks loaded afterwards with `env = 0`
    // pick up the new thread globals on both backends.
    let lua0 = Lua::new();
    lua0.load("setfenv(0, { answer = 42 })").exec().unwrap();
    assert_eq!(lua0.globals().raw_get::<i64>("answer").unwrap(), 42);
    assert_eq!(lua0.load("return answer").eval::<i64>().unwrap(), 42);

    let f2: Function = lua
        .load("return math.floor(3.7), string.len('abcd')")
        .set_environment(env)
        .into_function()
        .unwrap();
    let (fl, len): (i64, i64) = f2.call(()).unwrap();
    assert_eq!((fl, len), (3, 4));
}

#[test]
fn c_function_debug_name_and_malformed_bytecode_match() {
    let lua = Lua::new();
    let f = lua.create_function(|_, ()| Ok(1)).unwrap();
    let f: Function = unsafe {
        lua.exec_raw(f, |l| {
            ffi::lua_setcfunctionname(l, -1, c"parity_named".as_ptr());
        })
        .unwrap()
    };
    let info = f.info();
    assert_eq!(info.what, "C");
    assert_eq!(info.name.as_deref(), Some("parity_named"));

    // Out-of-range bytecode version (max is 14): `loadsafe` rejects this
    // before reading any protos. (Do NOT feed truncated protos to luaur:
    // its `read<T>` does not bounds-check against `size`.)
    let bad = [99u8, 0u8];
    let err = lua
        .load(&bad[..])
        .set_mode(ChunkMode::Binary)
        .set_name("@bad_chunk.luau")
        .into_function()
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("bad_chunk"),
        "load error should carry chunk name, got: {msg}"
    );
}

#[test]
fn callback_tuple_tails_and_registry_key_id() {
    let lua = Lua::new();
    let f = lua
        .create_function(|lua, (a, rest): (i64, MultiValue)| {
            let mut sum = a;
            for v in rest {
                sum += i64::from_lua(v, lua)?;
            }
            Ok(sum)
        })
        .unwrap();
    assert_eq!(f.call::<i64>((1, 2, 3)).unwrap(), 6);

    let g = lua
        .create_function(|_, (v, more): (i64, Variadic<i64>)| Ok((v, more.len() as i64)))
        .unwrap();
    assert_eq!(g.call::<(i64, i64)>((7, 8, 9)).unwrap(), (7, 2));
    assert_eq!(g.call::<(i64, i64)>(5).unwrap(), (5, 0));

    let nested = lua
        .create_function(|_, (a, (b, c)): (i64, (i64, i64))| Ok(a + b * 10 + c * 100))
        .unwrap();
    assert_eq!(nested.call::<i64>((1, 2, 3)).unwrap(), 321);

    let unit_tail = lua.create_function(|_, (a, ()): (i64, ())| Ok(a * 2)).unwrap();
    assert_eq!(unit_tail.call::<i64>(21).unwrap(), 42);

    let err = nested.call::<i64>((1, Value::Boolean(true), 3)).unwrap_err();
    let mut cur = &err;
    loop {
        match cur {
            mlua::Error::BadArgument { to, pos, .. } => {
                assert_eq!(to, &None);
                assert_eq!(*pos, 2);
                break;
            }
            mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } => {
                cur = cause;
            }
            other => panic!("expected BadArgument, got {other:?}"),
        }
    }

    let key = lua.create_registry_value(123i64).unwrap();
    assert!(key.id() > 0);
    assert_eq!(lua.registry_value::<i64>(&key).unwrap(), 123);
}

fn read_bc_varint(b: &[u8], off: &mut usize) -> u64 {
    let mut r = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = b[*off];
        *off += 1;
        assert!(shift < 64, "varint shift overflow at offset {}", *off - 1);
        r |= ((byte & 127) as u64) << shift;
        shift += 7;
        if byte & 128 == 0 {
            return r;
        }
    }
}

fn push_bc_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 127) as u8;
        v >>= 7;
        out.push(if v != 0 { byte | 128 } else { byte });
        if v == 0 {
            break;
        }
    }
}

/// Walks every v12+ proto and checks consumed bytes == length prefix, so a
/// compiler/loader framing drift fails here instead of corrupting `luau_load`.
fn assert_proto_boundaries(bc: &[u8], label: &str) {
    if bc[0] < 12 {
        return;
    }
    let typesversion = bc[1];
    let mut off = 2usize;
    let scount = read_bc_varint(bc, &mut off);
    for _ in 0..scount {
        let len = read_bc_varint(bc, &mut off) as usize;
        off += len;
    }
    if typesversion == 3 {
        while bc[off] != 0 {
            let _ = read_bc_varint(bc, &mut off);
            off += 1;
        }
        off += 1;
    }
    let pcount = read_bc_varint(bc, &mut off) as usize;
    for i in 0..pcount {
        let psize = read_bc_varint(bc, &mut off) as usize;
        let pstart = off;
        off += 4;
        let flags = bc[off];
        off += 1;
        let ts = read_bc_varint(bc, &mut off) as usize;
        off += ts;
        let sizecode = read_bc_varint(bc, &mut off) as usize;
        off += sizecode * 4;
        let sizek = read_bc_varint(bc, &mut off) as usize;
        for j in 0..sizek {
            let tag = bc[off];
            off += 1;
            match tag {
                0 => {}
                1 => off += 1,
                2 => off += 8,
                3 => {
                    let _ = read_bc_varint(bc, &mut off);
                }
                4 => off += 4,
                5 => {
                    let keys = read_bc_varint(bc, &mut off);
                    for _ in 0..keys {
                        let _ = read_bc_varint(bc, &mut off);
                    }
                }
                6 => {
                    let _ = read_bc_varint(bc, &mut off);
                }
                7 => off += 16,
                8 => {
                    let keys = read_bc_varint(bc, &mut off);
                    for _ in 0..keys {
                        let _ = read_bc_varint(bc, &mut off);
                        off += 4;
                    }
                }
                9 => {
                    off += 1;
                    let _ = read_bc_varint(bc, &mut off);
                }
                10 => {
                    let _ = read_bc_varint(bc, &mut off);
                    let np = read_bc_varint(bc, &mut off);
                    let nm = read_bc_varint(bc, &mut off);
                    for _ in 0..(np + nm) {
                        let _ = read_bc_varint(bc, &mut off);
                    }
                }
                11 => off += 32,
                _ => panic!("{label} proto {i} const {j}: unknown tag {tag} at {off}"),
            }
        }
        let sizep = read_bc_varint(bc, &mut off) as usize;
        for _ in 0..sizep {
            let _ = read_bc_varint(bc, &mut off);
        }
        let _linedefined = read_bc_varint(bc, &mut off);
        let _debugname = read_bc_varint(bc, &mut off);
        let lineinfo = bc[off];
        off += 1;
        if lineinfo != 0 {
            let logspan = bc[off] as usize;
            off += 1;
            let intervals = ((sizecode - 1) >> logspan) + 1;
            off += sizecode + intervals * 4;
        }
        let debuginfo = bc[off];
        off += 1;
        if debuginfo != 0 {
            let nl = read_bc_varint(bc, &mut off) as usize;
            for _ in 0..nl {
                for _ in 0..3 {
                    let _ = read_bc_varint(bc, &mut off);
                }
                off += 1;
            }
            let nu = read_bc_varint(bc, &mut off) as usize;
            for _ in 0..nu {
                let _ = read_bc_varint(bc, &mut off);
            }
        }
        let fb = read_bc_varint(bc, &mut off) as usize;
        for _ in 0..fb {
            let kind = bc[off];
            off += 1;
            let _ = read_bc_varint(bc, &mut off);
            assert!(kind <= 2, "{label} proto {i}: unknown feedback kind {kind}");
        }
        if flags & 0x8 != 0 {
            let _cost = read_bc_varint(bc, &mut off);
        }
        // v12+ readers seek to `pstart + psize`, so trailing bytes past the
        // fields a reader understands (e.g. a stripped inlinable cost varint)
        // are skipped; reading *past* `psize` is always a framing bug.
        assert!(
            off - pstart <= psize,
            "{label} proto {i}: consumed {} bytes > length prefix {psize}",
            off - pstart
        );
        off = pstart + psize;
    }
    let _mainid = read_bc_varint(bc, &mut off);
    assert_eq!(off, bc.len(), "{label}: trailing bytes after main proto id");
}

fn engine_compiler(backend: Backend, opt: u8) -> Compiler {
    Compiler::for_backend(backend)
        .set_optimization_level(opt)
        .set_debug_level(1)
        .set_vector_ctor("Vector3.new")
        .set_vector_type("Vector3")
        .set_mutable_globals(["Game", "Workspace", "_G", "game", "plugin", "script", "shared", "workspace"])
}

#[test]
fn engine_embedded_scripts_compile_and_load_bytecode() {
    let lua = Lua::new();
    for (name, src) in [
        ("library", include_str!("../../rustudio-engine/src/library.luau")),
        ("gui_input", include_str!("../../rustudio-engine/src/domains/gui_input.luau")),
    ] {
        for opt in [1u8, 0, 2] {
            let label = format!("{name} O{opt} {:?}", lua.backend());
            let comp = engine_compiler(lua.backend(), opt);
            let bc = comp
                .clone()
                .compile(src)
                .unwrap_or_else(|e| panic!("{label} compile failed: {e}"));
            assert_proto_boundaries(&bc, &label);
            lua.load(&bc[..])
                .set_mode(ChunkMode::Binary)
                .set_name(format!("={name}"))
                .into_function()
                .unwrap_or_else(|e| panic!("{label} binary load failed: {e}"));
        }
        // Source load through Lua::set_compiler (the engine's Runtime::new path).
        lua.set_compiler(engine_compiler(lua.backend(), 1));
        lua.load(src)
            .set_name(format!("={name}"))
            .into_function()
            .unwrap_or_else(|e| panic!("{name} source load on {:?} failed: {e}", lua.backend()));
    }
}

#[test]
fn inlinable_proto_64bit_cost_loads() {
    let lua = Lua::new();
    let mut proto = Vec::new();
    // header: maxstacksize=2, numparams=0, nups=0, isvararg=0, flags=LPF_INLINABLE
    proto.extend_from_slice(&[2, 0, 0, 0, 1 << 3]);
    push_bc_varint(&mut proto, 0); // typesize
    push_bc_varint(&mut proto, 1); // sizecode
    let ret = 22u32 | (1 << 16); // LOP_RETURN A=0 (bits 8..15) B=1 (bits 16..23): zero values
    proto.extend_from_slice(&ret.to_le_bytes());
    push_bc_varint(&mut proto, 0); // sizek
    push_bc_varint(&mut proto, 0); // sizep
    push_bc_varint(&mut proto, 0); // linedefined
    push_bc_varint(&mut proto, 0); // debugname
    proto.push(0); // lineinfo
    proto.push(0); // debuginfo
    push_bc_varint(&mut proto, 0); // feedbackvecsize
    push_bc_varint(&mut proto, 1u64 << 40); // 64-bit cost model

    let mut blob = vec![13, 3];
    push_bc_varint(&mut blob, 0); // string_count
    blob.push(0); // userdata type map terminator
    push_bc_varint(&mut blob, 1); // proto_count
    push_bc_varint(&mut blob, proto.len() as u64);
    blob.extend_from_slice(&proto);
    push_bc_varint(&mut blob, 0); // mainid
    assert_proto_boundaries(&blob, "cost64");

    let f = lua
        .load(&blob[..])
        .set_mode(ChunkMode::Binary)
        .set_name("=cost64")
        .into_function()
        .unwrap_or_else(|e| panic!("cost64 load on {:?} failed: {e}", lua.backend()));
    let n: MultiValue = f.call(()).expect("cost64 call failed");
    assert_eq!(n.len(), 0);
}

#[test]
fn coroutine_open_upvalue_survives_reentrant_rust_call() {
    let lua = Lua::new();
    let g = lua.globals();
    let connect = lua
        .create_function(|lua, cb: Function| {
            lua.globals().set("held_cb", cb)?;
            Ok("CONN")
        })
        .unwrap();
    g.set("connect", connect).unwrap();
    let trigger = lua
        .create_function(|lua, ()| {
            let cb: Function = lua.globals().get("held_cb")?;
            cb.call::<String>(())
        })
        .unwrap();
    g.set("trigger", trigger).unwrap();
    let out: String = lua
        .load(
            r#"
            local co = coroutine.create(function()
                local d
                d = connect(function()
                    return "inside:" .. tostring(d)
                end)
                local ok, r = pcall(trigger)
                return tostring(ok) .. ":" .. tostring(r) .. ":after:" .. tostring(d)
            end)
            local ok, res = coroutine.resume(co)
            local cb_ok, cb_res = pcall(held_cb)
            return tostring(ok) .. "|" .. tostring(res) .. "|late:" .. tostring(cb_ok) .. ":" .. tostring(cb_res)
            "#,
        )
        .eval()
        .unwrap();
    eprintln!("[coroutine upvalue] {:?} => {out}", lua.backend());
    assert!(
        out.contains("true:inside:CONN:after:CONN") && out.contains("late:true:inside:CONN"),
        "coroutine upvalue lost on {:?}: {out}",
        lua.backend()
    );
}

#[test]
fn c_continuation_error_unwind_restores_frame_and_closes_upvalues() {
    // Mirrors bridge_lua_method_errors: a Lua `pcall` in a coroutine wraps a
    // yieldable C continuation whose callee fails synchronously or after a
    // yield, and keeps a closure over an open upvalue in the unwound callee.
    unsafe extern "C-unwind" fn cont(l: *mut ffi::lua_State, status: c_int) -> c_int {
        unsafe {
            ffi::lua_cont_frame_ready(l);
            if status != ffi::LUA_OK {
                ffi::lua_error(l);
            }
            ffi::lua_gettop(l)
        }
    }
    unsafe extern "C-unwind" fn invoke(l: *mut ffi::lua_State) -> c_int {
        unsafe {
            let n = ffi::lua_gettop(l);
            ffi::lua_pcallyieldable(l, n - 1, ffi::LUA_MULTRET, 0)
        }
    }

    let lua = Lua::new();
    let f: Function = unsafe {
        lua.exec_raw((), |l| {
            ffi::lua_pushcclosurek(l, invoke, c"invoke".as_ptr(), 0, Some(cont));
        })
        .unwrap()
    };
    lua.globals().set("invoke", f).unwrap();
    let result: String = lua
        .load(
            r##"
            local saved
            local function probe(mode)
                local ok, err = pcall(invoke, function()
                    local up = "before"
                    saved = function(v)
                        if v ~= nil then up = v end
                        return up
                    end
                    if mode == "late" then coroutine.yield("waiting") end
                    local n = nil
                    return n.missing
                end)
                saved("after")
                local a, b = invoke(function() return 7, 8 end)
                return tostring(ok) .. "|" .. tostring(err) .. "|" .. saved() .. "|" .. tostring(a + b)
            end
            local co = coroutine.create(function()
                return probe("sync") .. "#" .. probe("late")
            end)
            local ok1, y = coroutine.resume(co)
            local ok2, out = coroutine.resume(co)
            return tostring(ok1) .. ":" .. tostring(y) .. ":" .. tostring(ok2) .. ":" .. tostring(out)
            "##,
        )
        .eval()
        .unwrap();
    assert!(
        result.starts_with("true:waiting:true:false|") && result.contains("|after|15#false|") && result.ends_with("|after|15"),
        "unexpected continuation unwind result: {result}"
    );
}

#[test]
fn bad_argument_survives_lua_pcall_as_error_value() {
    let lua = Lua::new();
    let fail = lua
        .create_function(|_, ()| -> Result<()> {
            Err(Error::BadArgument {
                to: Some("CFrame.Lerp".into()),
                pos: 2,
                name: None,
                cause: std::sync::Arc::new(Error::FromLuaConversionError {
                    from: "number",
                    to: "LCFrame".into(),
                    message: None,
                }),
            })
        })
        .unwrap();
    lua.globals().set("fail", fail).unwrap();
    let inspect = lua
        .create_function(|_, v: mlua::Value| -> Result<String> {
            match v {
                mlua::Value::Error(e) => {
                    let mut cur = e.as_ref();
                    loop {
                        match cur {
                            Error::BadArgument { to, pos, .. } => {
                                return Ok(format!("error:{:?}:{pos}", to.as_deref()));
                            }
                            Error::CallbackError { traceback, cause } => {
                                assert!(!traceback.is_empty(), "empty callback traceback");
                                cur = cause;
                            }
                            Error::WithContext { cause, .. } => cur = cause,
                            other => return Ok(format!("other-error:{other}")),
                        }
                    }
                }
                other => Ok(format!("not-error:{}", other.type_name())),
            }
        })
        .unwrap();
    lua.globals().set("inspect", inspect).unwrap();
    let out: String = lua
        .load(
            r#"
            local ok, err = pcall(fail)
            local first = tostring(err):match("^[^\n]*")
            return tostring(ok) .. "|" .. type(err) .. "|" .. first .. "|" .. inspect(err)
            "#,
        )
        .eval()
        .unwrap();
    assert_eq!(
        out,
        "false|userdata|bad argument #2 to `CFrame.Lerp`: error converting Lua number to LCFrame|error:Some(\"CFrame.Lerp\"):2"
    );
}


#[test]
fn safeenv_import_resolves_math_sin_not_acos() {
    let lua = Lua::new();
    let env = lua.create_table().unwrap();
    let mt = lua.create_table().unwrap();
    mt.set("__index", lua.globals()).unwrap();
    env.set_metatable(Some(mt)).unwrap();
    env.set_safeenv(true);

    let src = r#"
        local function probe(x, y)
            return {
                sin = math.sin(x), cos = math.cos(x), tan = math.tan(x),
                asin = math.asin(x), acos = math.acos(x), atan = math.atan(x),
                sinh = math.sinh(x), cosh = math.cosh(x), tanh = math.tanh(x),
                exp = math.exp(x), log = math.log(x), log10 = math.log10(x),
                rad = math.rad(x), deg = math.deg(x),
                pow = math.pow(x, y), atan2 = math.atan2(x, y), fmod = math.fmod(x, y),
                clamp = math.clamp(x, 0, 0.5), sign = math.sign(x), round = math.round(x),
            }
        end
        return probe(...)
    "#;
    for (native, use_env) in [(false, true), (true, false), (true, true)] {
        let source = if native { format!("--!native\n{src}") } else { src.to_string() };
        let mut chunk = lua.load(source);
        if use_env {
            chunk = chunk.set_environment(env.clone());
        }
        let f: Function = chunk.into_function().unwrap();
        let t: Table = f.call((0.25_f64, 2.0_f64)).unwrap();
        let (x, y) = (0.25_f64, 2.0_f64);
        let expected: &[(&str, f64)] = &[
            ("sin", x.sin()), ("cos", x.cos()), ("tan", x.tan()),
            ("asin", x.asin()), ("acos", x.acos()), ("atan", x.atan()),
            ("sinh", x.sinh()), ("cosh", x.cosh()), ("tanh", x.tanh()),
            ("exp", x.exp()), ("log", x.ln()), ("log10", x.log10()),
            ("rad", x.to_radians()), ("deg", x.to_degrees()),
            ("pow", x.powf(y)), ("atan2", x.atan2(y)), ("fmod", x % y),
            ("clamp", x.clamp(0.0, 0.5)), ("sign", 1.0), ("round", 0.0),
        ];
        let mut mismatches = Vec::new();
        for (k, want) in expected {
            let got: Value = t.raw_get(*k).unwrap();
            let ok = match &got {
                Value::Number(n) => (n - want).abs() <= 1e-12,
                Value::Integer(i) => (*i as f64 - want).abs() <= 1e-12,
                _ => false,
            };
            if !ok {
                mismatches.push(format!("{k}: got {got:?}, want {want}"));
            }
        }
        assert!(mismatches.is_empty(), "native={native} env={use_env}: {}", mismatches.join("; "));
    }
}

#[test]
fn numeric_for_loop_math_sin_sum() {
    let lua = Lua::new();
    let v3 = lua.create_table().unwrap();
    v3.set(
        "new",
        lua.create_function(|_, (x, y, z): (f32, f32, f32)| Ok(mlua::Vector::new(x, y, z))).unwrap(),
    )
    .unwrap();
    v3.set("yAxis", mlua::Vector::new(0.0, 1.0, 0.0)).unwrap();
    lua.globals().set("Vector3", v3).unwrap();
    let public = lua.create_table().unwrap();
    public.set("Vector3", lua.globals().get::<Table>("Vector3").unwrap()).unwrap();
    public.set("math", lua.globals().get::<Table>("math").unwrap()).unwrap();
    public.set("string", lua.globals().get::<Table>("string").unwrap()).unwrap();
    public.set("table", lua.globals().get::<Table>("table").unwrap()).unwrap();
    let pmt = lua.create_table().unwrap();
    let host = lua.globals();
    pmt.set(
        "__index",
        lua.create_function(move |_, (_t, k): (Table, Value)| host.raw_get::<Value>(k)).unwrap(),
    )
    .unwrap();
    public.set_metatable(Some(pmt)).unwrap();
    let env_mt = lua.create_table().unwrap();
    env_mt.set("__index", public).unwrap();
    let env = lua.create_table().unwrap();
    env.set_metatable(Some(env_mt)).unwrap();
    env.set_safeenv(true);

    for (opt, use_env) in [(1, false), (1, true), (2, true)] {
        lua.set_compiler(
            Compiler::for_backend(lua.backend())
                .set_optimization_level(opt)
                .set_debug_level(1)
                .set_vector_ctor("Vector3.new")
                .set_vector_type("Vector3")
                .set_mutable_globals(["Game", "Workspace", "_G", "game", "plugin", "script", "shared", "workspace"]),
        );
        let src = r#"--!native
            local function f(n)
                local s, v = 0, Vector3.new(1, 2, 3)
                for i = 1, n do s += math.sin(i * 0.01) * (i % 7) v = v * 0.5 + Vector3.yAxis end
                return s, v
            end
            local s, v = f(1000)
            return s, v, string.format("%.6f", s)
        "#;
        let mut chunk = lua.load(src);
        if use_env {
            chunk = chunk.set_environment(env.clone());
        }
        let (s, v, fmt): (f64, mlua::Vector, String) = chunk.eval().unwrap();
        assert!(
            (s - 548.7278005382649).abs() < 1e-6,
            "opt={opt} env={use_env}: s={s} fmt={fmt:?} v={v}"
        );
        assert_eq!(fmt, "548.727801", "opt={opt} env={use_env}");
        assert_eq!((v.x(), v.y(), v.z()), (0.0, 2.0, 0.0), "opt={opt} env={use_env}");
    }
}

/// Raw `ffi::*` calls made *outside* `exec_raw` (ambient `ACTIVE_BACKEND` is
/// `Mlua`) must route by the state pointer's owner, not the thread default.
/// With both backends live on one thread, writing main's thread data outside a
/// guard used to call C++ Luau's `lua_setthreaddata` on the `luaur` main state,
/// overwriting `LG::g.strt.hash` at +144 and segfaulting on the next intern.
#[test]
fn raw_ffi_outside_exec_raw_routes_to_owning_backend() {
    let mlua_vm = Lua::new_with_backend(Backend::Mlua);
    let luaur_vm = Lua::new_with_backend(Backend::Luaur);
    // Ambient thread backend outside any guard must be Mlua.
    for vm in [&mlua_vm, &luaur_vm] {
        let mut main: *mut ffi::lua_State = std::ptr::null_mut();
        unsafe {
            vm.exec_raw::<()>((), |s| {
                main = ffi::lua_mainthread(s);
            })
            .unwrap();
        }
        assert!(!main.is_null());
        // No BackendGuard active here: dispatch must come from `main` itself.
        unsafe {
            assert!(ffi::lua_getthreaddata(main).is_null(), "{:?}", vm.backend());
            ffi::lua_setthreaddata(main, 5usize as *mut std::ffi::c_void);
            assert_eq!(ffi::lua_getthreaddata(main) as usize, 5, "{:?}", vm.backend());
        }
        let g = vm.create_table().unwrap();
        g.set("marker", 42).unwrap();
        vm.set_named_registry_value("rs_script_G", g).unwrap();
        let back: Table = vm.named_registry_value("rs_script_G").unwrap();
        assert_eq!(back.get::<i64>("marker").unwrap(), 42, "{:?}", vm.backend());
        let s = vm.create_string("outside_guard_intern").unwrap();
        assert_eq!(s.to_string_lossy(), "outside_guard_intern", "{:?}", vm.backend());
        unsafe {
            ffi::lua_setthreaddata(main, std::ptr::null_mut());
            assert!(ffi::lua_getthreaddata(main).is_null(), "{:?}", vm.backend());
        }
    }
}

#[test]
fn luaur_runs_cpp_binary_in_script_environment() {
    // A C++ Luau compiler fixture, loaded through the same facade used by
    // the game, with a per-script safe environment and a Rust host callback.
    let lua = Lua::new_with_backend(Backend::Luaur);
    let bit32: Table = lua.globals().get("bit32").unwrap();
    let env = lua.create_table().unwrap();
    env.set("bit32", bit32).unwrap();
    env.set_safeenv(true);
    let bytes = include_bytes!("../../rustudio-join/tests/fixtures/luau-v9/calculation.luac");
    let f = lua.load(&bytes[..]).set_mode(ChunkMode::Binary)
        .set_environment(env).into_function().unwrap();
    assert_eq!(f.call::<f64>((4.0, 5.0)).unwrap(), 4670.0);

    let cpp = Compiler::for_backend(Backend::Mlua).set_optimization_level(1);
    let binary = cpp.compile("return host(6, 7)").unwrap();
    let env = lua.create_table().unwrap();
    env.set("host", lua.create_function(|_, (a, b): (i64, i64)| Ok(a * b)).unwrap()).unwrap();
    env.set_safeenv(true);
    let f = lua.load(&binary).set_mode(ChunkMode::Binary)
        .set_environment(env).into_function().unwrap();
    assert_eq!(f.call::<i64>(()).unwrap(), 42);
}

#[test]
fn raw_stack_value_reads_the_supplied_coroutine_stack() {
    for backend in [Backend::Mlua, Backend::Luaur] {
        let lua = Lua::new_with_backend(backend);
        let f = lua.create_function(|lua, ()| {
            lua.with_raw_state(|state| unsafe {
                let main = ffi::lua_mainthread(state);
                ffi::lua_pushinteger(state, 12345);
                let value = lua.with_current_state(main, || lua.raw_stack_value(state, -1));
                ffi::lua_pop(state, 1);
                match value? {
                    Value::Integer(n) => Ok(n),
                    Value::Number(n) => Ok(n as i64),
                    other => Err(Error::runtime(format!("wrong stack value: {other:?}"))),
                }
            })
        }).unwrap();
        lua.globals().set("check_stack", f).unwrap();
        let result: i64 = lua.load("local c = coroutine.create(check_stack) local ok, v = coroutine.resume(c) assert(ok, v) return v").eval().unwrap();
        assert_eq!(result, 12345, "{backend:?}");
    }
}

#[test]
fn luau_0746_fastpcall_binary_executes_on_both_backends_without_rewriting() {
    // Original Luau 0.746 compiler output, with actual FASTPCALL instructions.
    // The fixture exercises pcall, xpcall, errors, multiple returns and yields.
    let bytes = include_bytes!("fixtures/fastpcall_semantics.v14.bc");
    assert_eq!(bytes[0], 14);
    for backend in [Backend::Mlua, Backend::Luaur] {
        let lua = Lua::new_with_backend(backend);
        let result: String = lua.load(&bytes[..]).set_mode(ChunkMode::Binary)
            .set_name("=fastpcall_fixture").eval().unwrap();
        assert_eq!(result, "fastpcall-ok", "{backend:?}");
    }
}

#[test]
fn luaur_native_jit_toggle_and_deferred_compile() {
    // Exercises the NativeQueue workflow on both backends: load `--!native`
    // while JIT is paused (`enable_jit(false)`), restore JIT, run
    // `compile_native(&f)` on demand, and confirm results match including
    // pcall/error paths.
    let src = r#"--!native
local function sum(n: number): number
    local acc = 0
    for i = 1, n do
        acc += i
    end
    return acc
end
local ok, err = pcall(function() error("boom") end)
assert(not ok and string.find(tostring(err), "boom") ~= nil)
return sum(100)
"#;
    for backend in [Backend::Mlua, Backend::Luaur] {
        let lua = Lua::new_with_backend(backend);
        lua.enable_jit(false);
        let f = lua.load(src).set_name("=deferred_native").into_function().unwrap();
        lua.enable_jit(true);
        let v_interp: i64 = f.call(()).unwrap();
        assert_eq!(v_interp, 5050, "{backend:?} interp");
        lua.compile_native(&f);
        let v_native: i64 = f.call(()).unwrap();
        assert_eq!(v_native, 5050, "{backend:?} native");
    }
}

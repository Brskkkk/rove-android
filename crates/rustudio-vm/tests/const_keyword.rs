//! Separate test process: Luau feature flags are process-global.
use rustudio_vm::{Backend, Lua};

#[test]
fn luaur_const_binding_supports_roblox_semantics() {
    Lua::set_fflag("LuauConst2", true).unwrap();
    let lua = Lua::new_with_backend(Backend::Luaur);
    let value: i64 = lua.load("const t = { n = 1 }; t.n += 1; return t.n").eval().unwrap();
    assert_eq!(value, 2);
    assert!(lua.load("const x = 1; x = 2; return x").into_function().is_err());
    let shadow: i64 = lua.load("local const = 4; const += 1; return const").eval().unwrap();
    assert_eq!(shadow, 5);
}

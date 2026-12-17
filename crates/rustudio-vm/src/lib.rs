//! `rustudio-vm`: dual-backend Luau VM facade with `mlua` 0.12 API compatibility.
//!
//! In consumer crates this is renamed to `mlua`:
//! `mlua = { package = "rustudio-vm", path = "../../crates/rustudio-vm" }`.
//!
//! - `mlua` backend: C++ Luau 745 (`mlua` 0.12 + `luau0-src`), native JIT on x64.
//! - `luaur` backend: pure-Rust Luau VM (`TouseefX/luaur` @ `b4263520`), native JIT on x64/arm64 including Android.
//!
//! Select at startup via `RUSTUDIO_VM=luaur|mlua` or `set_default_backend(..)`
//! before creating the runtime; check a live VM with `lua.backend()`.

pub mod chunk;
pub mod ffi;
mod fflags;
mod buffer;
mod error;
pub mod function;
pub mod state;
mod string;
mod table;
pub mod thread;
mod traits;
mod types;
mod userdata;
mod value;

pub use crate::buffer::Buffer;
pub use crate::chunk::{Chunk, ChunkMode, Compiler};
pub use crate::error::{
    Error, ErrorContext, ExternalError, ExternalResult, Result, ResultContext,
};
pub use crate::function::Function;
pub use crate::state::{
    default_backend, refresh_default_backend_from_env, set_default_backend, AppDataRef,
    AppDataRefMut, Backend, BackendGuard, InterruptProc, Lua,
    LuaType, RegistryKey, WeakLua, COMPILE_TIME_DEFAULT,
};
pub use crate::string::LuaString;
/// `mlua` 0.12 names the string handle `mlua::String`.
pub use crate::string::LuaString as String;
pub use crate::table::{Table, TablePairs, TableSequence};
pub use crate::thread::Thread;
pub use crate::traits::{
    FromLua, FromLuaMulti, IntoLua, IntoLuaMulti, MaybeSend, MaybeSync, MultiValue, ObjectLike,
    Variadic,
};
pub use crate::types::{
    Debug, DebugEvent, DebugNames, DebugSource, FunctionInfo, MetaMethod, ThreadStatus, VmState,
};
pub use crate::userdata::{
    AnyUserData, Ud, UserData, UserDataFields, UserDataMethods, UserDataRef,
    UserDataRefMut,
};
pub use crate::value::{
    BorrowedBytes, BorrowedStr, Integer, LightUserData, Nil, Number, Value, Vector,
};

pub mod prelude {
    pub use crate::{
        AnyUserData as LuaAnyUserData, BorrowedBytes as LuaBorrowedBytes,
        BorrowedStr as LuaBorrowedStr, Buffer as LuaBuffer, Compiler as LuaCompiler,
        Either as LuaEither, Error as LuaError, ErrorContext as LuaErrorContext,
        ExternalError as LuaExternalError, ExternalResult as LuaExternalResult, FromLua,
        FromLuaMulti, Function as LuaFunction, FunctionInfo as LuaFunctionInfo,
        Integer as LuaInteger, IntoLua, IntoLuaMulti, LightUserData as LuaLightUserData, Lua,
        LuaString, MetaMethod as LuaMetaMethod, MultiValue as LuaMultiValue, Nil as LuaNil,
        Number as LuaNumber, ObjectLike as LuaObjectLike, RegistryKey as LuaRegistryKey,
        Result as LuaResult, Table as LuaTable, TablePairs as LuaTablePairs,
        TableSequence as LuaTableSequence, Thread as LuaThread, ThreadStatus as LuaThreadStatus,
        UserData as LuaUserData, UserDataFields as LuaUserDataFields,
        UserDataMethods as LuaUserDataMethods, UserDataRef as LuaUserDataRef,
        UserDataRefMut as LuaUserDataRefMut, Value as LuaValue, Variadic as LuaVariadic,
        Vector as LuaVector, VmState as LuaVmState, WeakLua,
    };
    pub use crate::chunk::{Chunk as LuaChunk, ChunkMode as LuaChunkMode};
}

pub use either::Either;

/// Formats a Luau number the way Luau's `tostring` does (up to 14 significant
/// digits, no trailing `.0` for whole numbers).
pub fn format_luau_number(n: f64) -> std::string::String {
    if n.is_nan() {
        return "nan".to_owned();
    }
    if n.is_infinite() {
        return if n.is_sign_negative() { "-inf" } else { "inf" }.to_owned();
    }
    if n == 0.0 {
        return if n.is_sign_negative() { "-0" } else { "0" }.to_owned();
    }
    n.to_string()
}

/// Recognize an uncaught luaur VM exception at a host panic boundary.
/// Normal Lua exceptions are handled inside the VM; reaching a host boundary
/// indicates a missing protected boundary. The VM/thread pointer in the
/// payload may already be dead after unwinding, so only its status is read.
pub fn luaur_exception_status(payload: &(dyn std::any::Any + Send)) -> Option<i32> {
    payload
        .downcast_ref::<luaur_vm::records::lua_exception::lua_exception>()
        .map(|e| e.getStatus())
}

/// Status (and optional throw site when captured by the VM) of an escaped
/// luaur exception, without dereferencing its VM pointer.
pub fn luaur_exception_origin(
    payload: &(dyn std::any::Any + Send),
) -> Option<(i32, Option<&'static std::panic::Location<'static>>)> {
    payload
        .downcast_ref::<luaur_vm::records::lua_exception::lua_exception>()
        .map(|e| (e.getStatus(), None))
}

#[cfg(test)]
mod exception_diagnostics_tests {
    #[test]
    fn distinguishes_vm_unwind_from_other_panic_payloads() {
        let exception = luaur_vm::records::lua_exception::lua_exception::lua_exception(
            std::ptr::null_mut(), 2,
        );
        assert_eq!(super::luaur_exception_status(&exception), Some(2));
        let (status, _origin) = super::luaur_exception_origin(&exception).unwrap();
        assert_eq!(status, 2);
        assert_eq!(super::luaur_exception_status(&"unrelated panic"), None);
        assert!(super::luaur_exception_origin(&"unrelated panic").is_none());
    }
}

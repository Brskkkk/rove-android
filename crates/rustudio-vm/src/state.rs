//! `Lua`, `WeakLua`, app-data guards, `RegistryKey`, and backend selection.

use std::any::{Any, TypeId};
use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::{Deref, DerefMut};
use std::sync::{Mutex, OnceLock};

use crate::chunk::Chunk;
use crate::ffi;
use crate::userdata::{
    FromLuaurMulti, FromMluaMulti, IntoLuaurMulti, IntoMluaMulti, Ud,
};
use crate::{
    AnyUserData, Buffer, Compiler, Debug, Error, FromLua, FromLuaMulti, Function, IntoLua,
    IntoLuaMulti, LuaString, Number, Result, Table, Thread, UserData, Value, Vector, VmState,
};

/// Which Luau VM implementation backs a [`Lua`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Backend {
    /// C++ Luau via `mlua` 0.12 + `luau0-src` (with native x64 codegen/JIT).
    Mlua,
    /// Pure-Rust Luau VM (`luaur` @ 8bb78731).
    Luaur,
}

impl Backend {
    pub const fn name(self) -> &'static str {
        match self {
            Backend::Mlua => "mlua",
            Backend::Luaur => "luaur",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mlua" | "cpp" | "luau" | "c++" => Some(Backend::Mlua),
            "luaur" | "rust" => Some(Backend::Luaur),
            _ => None,
        }
    }
}

/// 32-bit ARM builds run Luaur exclusively: the mlua C++ Luau backend
/// does not support arm32, and the pure-Rust Luaur does. Every backend
/// selection point below honours this over the env var and callers.
pub const FORCE_LUAUR: bool = cfg!(target_arch = "arm");

/// Default backend when `RUSTUDIO_VM` is unset (build-time selectable).
pub const COMPILE_TIME_DEFAULT: Backend = if FORCE_LUAUR || cfg!(feature = "default-luaur") {
    Backend::Luaur
} else {
    Backend::Mlua
};

fn env_or_compile_default() -> Backend {
    if FORCE_LUAUR {
        Backend::Luaur
    } else {
        std::env::var("RUSTUDIO_VM")
            .ok()
            .and_then(|v| Backend::parse(&v))
            .unwrap_or(COMPILE_TIME_DEFAULT)
    }
}

/// Process-wide default backend, initialized once from `RUSTUDIO_VM`
/// (`luaur` | `mlua`) and overridable before the first VM is created (UI toggle).
static DEFAULT_BACKEND: OnceLock<Mutex<Backend>> = OnceLock::new();

pub fn default_backend() -> Backend {
    let lock = DEFAULT_BACKEND.get_or_init(|| Mutex::new(env_or_compile_default()));
    *lock.lock().unwrap_or_else(|e| e.into_inner())
}

/// Overrides the process-wide default backend for VMs created afterwards.
/// Existing `Lua` instances keep the backend they were created with.
pub fn set_default_backend(backend: Backend) {
    let lock = DEFAULT_BACKEND.get_or_init(|| Mutex::new(env_or_compile_default()));
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = if FORCE_LUAUR { Backend::Luaur } else { backend };
}

/// Re-reads `RUSTUDIO_VM` (e.g. after Studio's `debug.rustudio.env` settings
/// are applied) into the default backend used for newly created VMs.
pub fn refresh_default_backend_from_env() {
    if FORCE_LUAUR {
        return;
    }
    if let Some(b) = std::env::var("RUSTUDIO_VM").ok().and_then(|v| Backend::parse(&v)) {
        set_default_backend(b);
    }
}

thread_local! {
    /// Set while executing inside `exec_raw`, callbacks, calls, and resumes so
    /// `crate::ffi::*` dispatches to the VM that owns the running `lua_State`.
    static ACTIVE_BACKEND: Cell<Backend> = const { Cell::new(Backend::Mlua) };
}

#[inline(always)]
pub(crate) fn active_backend() -> Backend {
    ACTIVE_BACKEND.with(Cell::get)
}

pub struct BackendGuard(Backend);
impl BackendGuard {
    pub fn enter(backend: Backend) -> Self {
        let prev = ACTIVE_BACKEND.with(|c| c.replace(backend));
        BackendGuard(prev)
    }
}
impl Drop for BackendGuard {
    fn drop(&mut self) {
        ACTIVE_BACKEND.with(|c| c.set(self.0));
    }
}

/// Reverse map `TypeId::of::<Ud<T>>()` -> `TypeId::of::<T>()` so raw fast paths
/// asking for `userdata_type_at` see `T`'s `TypeId`.
static BRIDGED_TYPES: OnceLock<Mutex<HashMap<TypeId, TypeId>>> = OnceLock::new();

fn unbridged_type_id(id: TypeId) -> TypeId {
    let map = BRIDGED_TYPES.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(g) = map.lock() {
        if let Some(&real) = g.get(&id) {
            return real;
        }
    }
    id
}

fn record_bridged_type<T: 'static>() {
    let map = BRIDGED_TYPES.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut g) = map.lock() {
        g.insert(TypeId::of::<Ud<T>>(), TypeId::of::<T>());
    }
}

/// A Luau VM instance on either backend. Cheap to clone (reference-counted).
#[derive(Clone)]
pub enum Lua {
    Mlua(mlua_c::Lua),
    Luaur(luaur_rt::Lua),
}

impl fmt::Debug for Lua {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Lua({})", self.backend().name())
    }
}

impl Lua {
    /// Creates a VM with all standard Luau libraries, using the process default
    /// backend (`RUSTUDIO_VM=luaur|mlua`, or `set_default_backend`).
    pub fn new() -> Lua {
        Self::new_with_backend(default_backend())
    }

    pub fn new_with_backend(backend: Backend) -> Lua {
        let backend = if FORCE_LUAUR { Backend::Luaur } else { backend };
        let _guard = BackendGuard::enter(backend);
        match backend {
            Backend::Mlua => Lua::Mlua(mlua_c::Lua::new()),
            Backend::Luaur => Lua::Luaur(luaur_rt::Lua::new()),
        }
    }

    /// Alias for [`Lua::new`], matching `mlua::Lua::unsafe_new`.
    pub fn unsafe_new() -> Lua {
        Self::new()
    }

    pub fn unsafe_new_with_backend(backend: Backend) -> Lua {
        Self::new_with_backend(backend)
    }

    #[inline]
    pub fn backend(&self) -> Backend {
        match self {
            Lua::Mlua(_) => Backend::Mlua,
            Lua::Luaur(_) => Backend::Luaur,
        }
    }

    #[inline]
    pub fn is_mlua(&self) -> bool {
        matches!(self, Lua::Mlua(_))
    }

    #[inline]
    pub fn is_luaur(&self) -> bool {
        matches!(self, Lua::Luaur(_))
    }

    #[inline]
    pub fn enter(&self) -> BackendGuard {
        BackendGuard::enter(self.backend())
    }

    /// Underlying `mlua::Lua` when this VM runs on mlua.
    pub fn as_mlua(&self) -> Option<&mlua_c::Lua> {
        match self {
            Lua::Mlua(m) => Some(m),
            Lua::Luaur(_) => None,
        }
    }

    /// Underlying `luaur_rt::Lua` when this VM runs on luaur.
    pub fn as_luaur(&self) -> Option<&luaur_rt::Lua> {
        match self {
            Lua::Mlua(_) => None,
            Lua::Luaur(l) => Some(l),
        }
    }

    pub fn weak(&self) -> WeakLua {
        match self {
            Lua::Mlua(m) => WeakLua::Mlua(m.weak()),
            Lua::Luaur(l) => WeakLua::Luaur(l.weak()),
        }
    }

    pub fn globals(&self) -> Table {
        match self {
            Lua::Mlua(m) => Table::Mlua(m.globals()),
            Lua::Luaur(l) => Table::Luaur(l.globals()),
        }
    }

    pub fn load(&self, source: impl AsRef<[u8]>) -> Chunk {
        let src: std::sync::Arc<[u8]> = std::sync::Arc::from(source.as_ref());
        match self {
            Lua::Mlua(m) => Chunk::new_mlua(self.clone(), src, |bytes| m.load(bytes)),
            Lua::Luaur(l) => Chunk::new_luaur(self.clone(), l.load(&src[..])),
        }
    }

    pub fn create_table(&self) -> Result<Table> {
        match self {
            Lua::Mlua(m) => m.create_table().map(Table::Mlua).map_err(Error::from),
            Lua::Luaur(l) => Ok(Table::Luaur(l.create_table())),
        }
    }

    pub fn create_table_with_capacity(&self, narr: usize, nrec: usize) -> Result<Table> {
        match self {
            Lua::Mlua(m) => m
                .create_table_with_capacity(narr, nrec)
                .map(Table::Mlua)
                .map_err(Error::from),
            Lua::Luaur(l) => l
                .create_table_with_capacity(narr, nrec)
                .map(Table::Luaur)
                .map_err(Error::from),
        }
    }

    pub fn create_sequence_from<V: IntoLua, I: IntoIterator<Item = V>>(&self, iter: I) -> Result<Table> {
        let iter = iter.into_iter();
        let (lo, _) = iter.size_hint();
        let t = self.create_table_with_capacity(lo, 0)?;
        for v in iter {
            t.raw_push(v)?;
        }
        Ok(t)
    }

    pub fn create_string(&self, s: impl AsRef<[u8]>) -> Result<LuaString> {
        let s = s.as_ref();
        match self {
            Lua::Mlua(m) => m.create_string(s).map(LuaString::Mlua).map_err(Error::from),
            Lua::Luaur(l) => Ok(LuaString::Luaur(l.create_string(s))),
        }
    }

    pub fn create_buffer(&self, data: impl AsRef<[u8]>) -> Result<Buffer> {
        let data = data.as_ref();
        match self {
            Lua::Mlua(m) => m.create_buffer(data).map(Buffer::Mlua).map_err(Error::from),
            Lua::Luaur(l) => l.create_buffer(data).map(Buffer::Luaur).map_err(Error::from),
        }
    }

    pub fn create_buffer_with_capacity(&self, size: usize) -> Result<Buffer> {
        match self {
            Lua::Mlua(m) => m.create_buffer_with_capacity(size).map(Buffer::Mlua).map_err(Error::from),
            Lua::Luaur(l) => l.create_buffer_with_capacity(size).map(Buffer::Luaur).map_err(Error::from),
        }
    }

    pub fn create_userdata<T: UserData + 'static>(&self, data: T) -> Result<AnyUserData> {
        record_bridged_type::<T>();
        match self {
            Lua::Mlua(m) => m
                .create_userdata(Ud(data))
                .map(AnyUserData::Mlua)
                .map_err(Error::from),
            Lua::Luaur(l) => l
                .create_userdata(Ud(data))
                .map(AnyUserData::Luaur)
                .map_err(Error::from),
        }
    }

    pub fn create_function<F, A, R>(&self, func: F) -> Result<Function>
    where
        F: Fn(&Lua, A) -> Result<R> + 'static,
        A: FromLuaMulti,
        R: IntoLuaMulti,
    {
        match self {
            Lua::Mlua(m) => m
                .create_function(move |m_lua, args: FromMluaMulti<A>| {
                    let lua = Lua::Mlua(m_lua.clone());
                    let _g = lua.enter();
                    func(&lua, args.0).map(IntoMluaMulti).map_err(mlua_c::Error::from)
                })
                .map(Function::Mlua)
                .map_err(Error::from),
            Lua::Luaur(l) => l
                .create_function(move |l_lua, args: FromLuaurMulti<A>| {
                    let lua = Lua::Luaur(l_lua.clone());
                    let _g = lua.enter();
                    func(&lua, args.0).map(IntoLuaurMulti).map_err(luaur_rt::Error::from)
                })
                .map(Function::Luaur)
                .map_err(Error::from),
        }
    }

    pub fn create_function_mut<F, A, R>(&self, func: F) -> Result<Function>
    where
        F: FnMut(&Lua, A) -> Result<R> + 'static,
        A: FromLuaMulti,
        R: IntoLuaMulti,
    {
        let mut func = func;
        match self {
            Lua::Mlua(m) => m
                .create_function_mut(move |m_lua, args: FromMluaMulti<A>| {
                    let lua = Lua::Mlua(m_lua.clone());
                    let _g = lua.enter();
                    func(&lua, args.0).map(IntoMluaMulti).map_err(mlua_c::Error::from)
                })
                .map(Function::Mlua)
                .map_err(Error::from),
            Lua::Luaur(l) => l
                .create_function_mut(move |l_lua, args: FromLuaurMulti<A>| {
                    let lua = Lua::Luaur(l_lua.clone());
                    let _g = lua.enter();
                    func(&lua, args.0).map(IntoLuaurMulti).map_err(luaur_rt::Error::from)
                })
                .map(Function::Luaur)
                .map_err(Error::from),
        }
    }

    pub fn create_thread(&self, func: Function) -> Result<Thread> {
        let _g = self.enter();
        match (self, func) {
            (Lua::Mlua(m), Function::Mlua(f)) => m.create_thread(f).map(Thread::Mlua).map_err(Error::from),
            (Lua::Luaur(l), Function::Luaur(f)) => l.create_thread(f).map(Thread::Luaur).map_err(Error::from),
            _ => Err(Error::runtime("function belongs to another VM")),
        }
    }

    pub fn current_thread(&self) -> Thread {
        match self {
            Lua::Mlua(m) => Thread::Mlua(m.current_thread()),
            Lua::Luaur(l) => Thread::Luaur(l.current_thread()),
        }
    }

    pub fn coerce_string(&self, value: Value) -> Result<Option<LuaString>> {
        match self {
            Lua::Mlua(m) => m
                .coerce_string(value.into_mlua()?)
                .map(|opt| opt.map(LuaString::Mlua))
                .map_err(Error::from),
            Lua::Luaur(l) => l
                .coerce_string(value.into_luaur()?)
                .map(|opt| opt.map(LuaString::Luaur))
                .map_err(Error::from),
        }
    }

    pub fn coerce_number(&self, value: Value) -> Result<Option<Number>> {
        match self {
            Lua::Mlua(m) => m.coerce_number(value.into_mlua()?).map_err(Error::from),
            Lua::Luaur(l) => l.coerce_number(value.into_luaur()?).map_err(Error::from),
        }
    }

    pub fn create_registry_value(&self, value: impl IntoLua) -> Result<RegistryKey> {
        let v = value.into_lua(self)?;
        match self {
            Lua::Mlua(m) => m
                .create_registry_value(v.into_mlua()?)
                .map(RegistryKey::Mlua)
                .map_err(Error::from),
            Lua::Luaur(l) => l
                .create_registry_value(v.into_luaur()?)
                .map(RegistryKey::Luaur)
                .map_err(Error::from),
        }
    }

    pub fn registry_value<V: FromLua>(&self, key: &RegistryKey) -> Result<V> {
        let v = match (self, key) {
            (Lua::Mlua(m), RegistryKey::Mlua(k)) => {
                Value::from_mlua(m.registry_value::<mlua_c::Value>(k).map_err(Error::from)?)
            }
            (Lua::Luaur(l), RegistryKey::Luaur(k)) => {
                Value::from_luaur(l.registry_value::<luaur_rt::Value>(k).map_err(Error::from)?)
            }
            _ => return Err(Error::MismatchedRegistryKey),
        };
        V::from_lua(v, self)
    }

    pub fn replace_registry_value(&self, key: &mut RegistryKey, value: impl IntoLua) -> Result<()> {
        let v = value.into_lua(self)?;
        match (self, key) {
            (Lua::Mlua(m), RegistryKey::Mlua(k)) => {
                m.replace_registry_value(k, v.into_mlua()?).map_err(Error::from)
            }
            (Lua::Luaur(l), RegistryKey::Luaur(k)) => {
                l.replace_registry_value(k, v.into_luaur()?).map_err(Error::from)
            }
            _ => Err(Error::MismatchedRegistryKey),
        }
    }

    pub fn remove_registry_value(&self, key: RegistryKey) -> Result<()> {
        match (self, key) {
            (Lua::Mlua(m), RegistryKey::Mlua(k)) => m.remove_registry_value(k).map_err(Error::from),
            (Lua::Luaur(l), RegistryKey::Luaur(k)) => l.remove_registry_value(k).map_err(Error::from),
            _ => Err(Error::MismatchedRegistryKey),
        }
    }

    pub fn set_named_registry_value(&self, name: &str, value: impl IntoLua) -> Result<()> {
        let v = value.into_lua(self)?;
        match self {
            Lua::Mlua(m) => m.set_named_registry_value(name, v.into_mlua()?).map_err(Error::from),
            Lua::Luaur(l) => l.set_named_registry_value(name, v.into_luaur()?).map_err(Error::from),
        }
    }

    pub fn named_registry_value<V: FromLua>(&self, name: &str) -> Result<V> {
        let v = match self {
            Lua::Mlua(m) => {
                Value::from_mlua(m.named_registry_value::<mlua_c::Value>(name).map_err(Error::from)?)
            }
            Lua::Luaur(l) => {
                Value::from_luaur(l.named_registry_value::<luaur_rt::Value>(name).map_err(Error::from)?)
            }
        };
        V::from_lua(v, self)
    }

    pub fn unset_named_registry_value(&self, name: &str) -> Result<()> {
        match self {
            Lua::Mlua(m) => m.unset_named_registry_value(name).map_err(Error::from),
            Lua::Luaur(l) => l.unset_named_registry_value(name).map_err(Error::from),
        }
    }

    // ---------------------------------------------------------- app data

    pub fn set_app_data<T: 'static>(&self, data: T) -> Option<T> {
        match self {
            Lua::Mlua(m) => m.set_app_data(data),
            Lua::Luaur(l) => {
                l.set_app_data(data);
                None
            }
        }
    }

    pub fn app_data_ref<T: 'static>(&self) -> Option<AppDataRef<'_, T>> {
        match self {
            Lua::Mlua(m) => m.app_data_ref::<T>().map(AppDataRef::Mlua),
            Lua::Luaur(l) => l.app_data_ref::<T>().map(|r| AppDataRef::Luaur(r, std::marker::PhantomData)),
        }
    }

    pub fn app_data_mut<T: 'static>(&self) -> Option<AppDataRefMut<'_, T>> {
        match self {
            Lua::Mlua(m) => m.app_data_mut::<T>().map(AppDataRefMut::Mlua),
            Lua::Luaur(l) => l.app_data_mut::<T>().map(|r| AppDataRefMut::Luaur(r, std::marker::PhantomData)),
        }
    }

    pub fn try_app_data_ref<T: 'static>(&self) -> std::result::Result<Option<AppDataRef<'_, T>>, std::cell::BorrowError> {
        match self {
            Lua::Mlua(m) => m.try_app_data_ref::<T>().map(|o| o.map(AppDataRef::Mlua)),
            Lua::Luaur(l) => match l.try_app_data_ref::<T>() {
                Ok(o) => Ok(o.map(|r| AppDataRef::Luaur(r, std::marker::PhantomData))),
                Err(_) => Err(force_borrow_error()),
            },
        }
    }

    pub fn try_app_data_mut<T: 'static>(&self) -> std::result::Result<Option<AppDataRefMut<'_, T>>, std::cell::BorrowMutError> {
        match self {
            Lua::Mlua(m) => m.try_app_data_mut::<T>().map(|o| o.map(AppDataRefMut::Mlua)),
            Lua::Luaur(l) => match l.try_app_data_mut::<T>() {
                Ok(o) => Ok(o.map(|r| AppDataRefMut::Luaur(r, std::marker::PhantomData))),
                Err(_) => Err(force_borrow_mut_error()),
            },
        }
    }

    pub fn remove_app_data<T: 'static>(&self) -> Option<T> {
        match self {
            Lua::Mlua(m) => m.remove_app_data::<T>(),
            Lua::Luaur(l) => l.remove_app_data::<T>(),
        }
    }

    // ---------------------------------------------------------- VM control

    pub fn gc_collect(&self) -> Result<()> {
        match self {
            Lua::Mlua(m) => m.gc_collect().map_err(Error::from),
            Lua::Luaur(l) => l.gc_collect().map_err(Error::from),
        }
    }

    /// Tune Luau's incremental GC (`LUA_GCSETGOAL` and `LUA_GCSETSTEPMUL`).
    /// Non-positive values leave that parameter unchanged.
    pub fn gc_tune(&self, goal: i32, step_mul: i32) {
        match self {
            Lua::Mlua(m) => {
                let mut params = mlua_c::state::GcIncParams::default();
                if goal > 0 {
                    params = params.goal(goal as std::ffi::c_int);
                }
                if step_mul > 0 {
                    params = params.step_multiplier(step_mul as std::ffi::c_int);
                }
                m.gc_set_mode(mlua_c::state::GcMode::Incremental(params));
            }
            Lua::Luaur(l) => {
                l.gc_inc(goal as std::ffi::c_int, step_mul as std::ffi::c_int, 0);
            }
        }
    }

    pub fn used_memory(&self) -> usize {
        match self {
            Lua::Mlua(m) => m.used_memory(),
            Lua::Luaur(l) => l.used_memory(),
        }
    }

    pub fn sandbox(&self, enabled: bool) -> Result<()> {
        match self {
            Lua::Mlua(m) => m.sandbox(enabled).map_err(Error::from),
            Lua::Luaur(l) => l.sandbox(enabled).map_err(Error::from),
        }
    }

    pub fn set_interrupt<F>(&self, callback: F)
    where
        F: Fn(&Lua) -> Result<VmState> + 'static,
    {
        match self {
            Lua::Mlua(m) => {
                m.set_interrupt(move |m_lua| {
                    let lua = Lua::Mlua(m_lua.clone());
                    let _g = lua.enter();
                    match callback(&lua).map_err(mlua_c::Error::from)? {
                        VmState::Continue => Ok(mlua_c::VmState::Continue),
                        VmState::Yield => Ok(mlua_c::VmState::Yield),
                    }
                });
            }
            Lua::Luaur(l) => {
                l.set_interrupt(move |l_lua| {
                    let lua = Lua::Luaur(l_lua.clone());
                    let _g = lua.enter();
                    match callback(&lua).map_err(luaur_rt::Error::from)? {
                        VmState::Continue => Ok(luaur_rt::VmState::Continue),
                        VmState::Yield => Ok(luaur_rt::VmState::Yield),
                    }
                });
            }
        }
    }

    pub fn set_type_metatable<T: LuaType>(&self, metatable: Option<Table>) {
        match self {
            Lua::Mlua(m) => {
                let mt = match metatable {
                    Some(Table::Mlua(t)) => Some(t),
                    _ => None,
                };
                if TypeId::of::<T>() == TypeId::of::<Vector>() {
                    m.set_type_metatable::<mlua_c::Vector>(mt);
                }
            }
            Lua::Luaur(l) => {
                let mt = match metatable {
                    Some(Table::Luaur(t)) => Some(t),
                    _ => None,
                };
                if TypeId::of::<T>() == TypeId::of::<Vector>() {
                    l.set_type_metatable::<luaur_rt::Vector>(mt);
                }
            }
        }
    }

    pub fn set_compiler(&self, compiler: Compiler) {
        match (self, compiler) {
            (Lua::Mlua(m), Compiler::Mlua(c)) => m.set_compiler(c),
            (Lua::Luaur(l), Compiler::Luaur(c)) => l.set_compiler(c),
            _ => {}
        }
    }

    /// Toggles JIT compilation of `--!native` / `@native` chunks on load across
    /// both `mlua` and `luaur` backends (honors `RUSTUDIO_NO_NATIVE=1` and
    /// `NativeQueue` deferred loading).
    pub fn enable_jit(&self, enable: bool) {
        match self {
            Lua::Mlua(m) => m.enable_jit(enable),
            Lua::Luaur(l) => l.enable_jit(enable),
        }
    }

    /// Compiles `--!native` / `@native` protos of an already-loaded function
    /// immediately on either backend (used by `NativeQueue` / `native_drain`).
    pub fn compile_native(&self, f: &Function) {
        match (self, f) {
            (Lua::Mlua(m), Function::Mlua(f)) => m.compile_native(f),
            (Lua::Luaur(l), Function::Luaur(f)) => l.compile_native(f),
            _ => {}
        }
    }

    /// Whether the `luaur` backend has native JIT codegen compiled in and
    /// supported on the current CPU/OS (including Android `aarch64` & `x86_64`).
    pub fn luaur_codegen_supported() -> bool {
        luaur_rt::Lua::codegen_supported()
    }
    /// Sets a Luau fast-flag by name on both backends (see `runtime::luau_flags`).
    pub fn set_fflag(name: &str, enabled: bool) -> std::result::Result<(), ()> {
        // C++ Luau's flag table is global for the process; set it whenever the
        // C++ library is linked in, and mirror it onto luaur's own FFlag table.
        let m = mlua_c::Lua::set_fflag(name, enabled);
        let l = crate::fflags::set_luaur_fflag(name, enabled);
        if m.is_ok() || l.is_ok() { Ok(()) } else { Err(()) }
    }

    /// Recovers the owning facade [`Lua`] from any live thread state of this VM.
    /// Must be called from within a callback/raw C entry of that VM.
    ///
    /// # Safety
    /// `state` must be a live `lua_State` of a VM created on this OS thread.
    pub unsafe fn get_or_init_from_ptr(state: *mut ffi::lua_State) -> Lua {
        if unsafe { ffi::backend_of(state) } == Backend::Luaur {
            let l = unsafe { luaur_rt::lua_from_state(state.cast()) }
                .expect("luaur VM already destroyed");
            Lua::Luaur(l)
        } else {
            let m = unsafe { mlua_c::Lua::get_or_init_from_ptr(state) };
            Lua::Mlua(m.clone())
        }
    }

    /// Runs `f` on `th`'s raw state with both the active backend and the VM's
    /// current thread set to `th` (for host-side inspection of a coroutine).
    pub fn with_thread_state<R>(&self, th: &Thread, f: impl FnOnce(*mut ffi::lua_State) -> R) -> R {
        let _g = self.enter();
        let state = th.state();
        unsafe { self.with_current_state(state, || f(state)) }
    }

    /// Takes the currently installed VM interrupt proc out of its slot.
    pub fn take_interrupt_proc(&self) -> Option<InterruptProc> {
        let slot = self.interrupt_slot_ptr();
        if slot.is_null() {
            return None;
        }
        unsafe { (*slot).take() }
    }

    /// Runs `f` directly on the current thread's raw state without a protected
    /// call (matches `mlua::Lua::exec_raw_lua` on mlua).
    pub fn with_raw_state<R>(&self, f: impl FnOnce(*mut ffi::lua_State) -> Result<R>) -> Result<R> {
        let _g = self.enter();
        match self {
            Lua::Mlua(m) => m.exec_raw_lua(|raw| f(raw.state())),
            Lua::Luaur(l) => f(l.state().cast()),
        }
    }

    /// Reads the `Value` at stack `idx` of `state` without a protected call.
    ///
    /// # Safety
    /// `state` must belong to this VM and `idx` must be a valid stack index.
    pub unsafe fn raw_stack_value(&self, state: *mut ffi::lua_State, idx: std::ffi::c_int) -> Result<Value> {
        let _g = self.enter();
        // The raw API accepts an explicit thread. It may differ from the
        // currently installed thread (e.g. nested coroutine callbacks).
        unsafe { self.with_current_state(state, || match self {
            Lua::Mlua(m) => m
                .exec_raw_lua(|raw| unsafe { raw.rs_stack_value(idx) })
                .map(Value::from_mlua)
                .map_err(Error::from),
            Lua::Luaur(l) => luaur_rt::value_from_stack(l, idx)
                .map(Value::from_luaur)
                .map_err(Error::from),
        }) }
    }

    /// VM-unique key for a raw state belonging to this VM (main `lua_State*`).
    ///
    /// # Safety
    /// `state` must be a live thread of this VM.
    pub unsafe fn vm_key(&self, state: *mut ffi::lua_State) -> usize {
        let _g = self.enter();
        unsafe { ffi::lua_mainthread(state) as usize }
    }

    /// Reads Luau's per-thread host pointer (`lua_getthreaddata`).
    pub fn thread_data(&self, th: &Thread) -> *mut std::ffi::c_void {
        let _g = self.enter();
        unsafe { ffi::lua_getthreaddata(th.state()) }
    }

    /// Writes Luau's per-thread host pointer (`lua_setthreaddata`).
    pub fn set_thread_data(&self, th: &Thread, data: *mut std::ffi::c_void) {
        let _g = self.enter();
        unsafe { ffi::lua_setthreaddata(th.state(), data) }
    }

    /// Type of VM interrupt callbacks (identical ABI on both backends).
    /// Pointer to this VM's `lua_Callbacks.interrupt` slot (`userdata` precedes
    /// `interrupt` in both `mlua-sys` and `luaur-vm`, with identical type).
    /// Valid for the lifetime of this VM; used by the watchdog timer thread.
    pub fn interrupt_slot_ptr(&self) -> *mut Option<InterruptProc> {
        unsafe {
            match self {
                Lua::Mlua(m) => {
                    let mut out = std::ptr::null_mut();
                    let _ = m.exec_raw::<()>((), |s| {
                        out = &mut (*mlua_c::ffi::lua_callbacks(s)).interrupt;
                    });
                    out
                }
                Lua::Luaur(l) => {
                    let mut out = std::ptr::null_mut();
                    let _ = l.exec_raw::<(), _>((), |s| {
                        out = std::ptr::addr_of_mut!(
                            (*luaur_vm::functions::lua_callbacks::lua_callbacks(s)).interrupt
                        )
                        .cast();
                    });
                    out
                }
            }
        }
    }

    /// Installs Luau's `userthread` callback (identity inheritance on create,
    /// cleanup on destroy). Wraps in an `extern "C"` shim on `luaur`.
    pub fn set_userthread_hook(
        &self,
        hook: unsafe extern "C-unwind" fn(*mut ffi::lua_State, *mut ffi::lua_State),
    ) -> Result<()> {
        let _g = self.enter();
        unsafe {
            match self {
                Lua::Mlua(m) => {
                    mlua_userthread_shim::install(hook);
                    m.exec_raw::<()>((), |s| {
                        (*mlua_c::ffi::lua_callbacks(s)).userthread = Some(mlua_userthread_shim::dispatch);
                    })
                    .map_err(Error::from)
                }
                Lua::Luaur(l) => {
                    luaur_userthread_shim::install(hook);
                    l.exec_raw::<(), _>((), |s| {
                        (*luaur_vm::functions::lua_callbacks::lua_callbacks(s)).userthread =
                            Some(luaur_userthread_shim::dispatch);
                    })
                    .map_err(Error::from)
                }
            }
        }
    }

    /// Installs Luau's `useratom` callback.
    pub fn set_useratom_hook(
        &self,
        hook: unsafe extern "C-unwind" fn(*mut ffi::lua_State, *const std::ffi::c_char, usize) -> i16,
    ) -> Result<()> {
        let _g = self.enter();
        unsafe {
            match self {
                Lua::Mlua(m) => {
                    mlua_useratom_shim::install(hook);
                    m.exec_raw::<()>((), |s| {
                        (*mlua_c::ffi::lua_callbacks(s)).useratom = Some(mlua_useratom_shim::dispatch);
                    })
                    .map_err(Error::from)
                }
                Lua::Luaur(l) => {
                    luaur_useratom_shim::install(hook);
                    l.exec_raw::<(), _>((), |s| {
                        (*luaur_vm::functions::lua_callbacks::lua_callbacks(s)).useratom =
                            Some(luaur_useratom_shim::dispatch);
                    })
                    .map_err(Error::from)
                }
            }
        }
    }

    pub fn inspect_stack<R>(&self, level: usize, f: impl FnOnce(&Debug) -> R) -> Option<R> {
        let _g = self.enter();
        match self {
            Lua::Mlua(m) => m.inspect_stack(level, |d| f(&Debug::from_mlua(d))),
            Lua::Luaur(l) => l.inspect_stack(level).map(|d| f(&Debug::from_luaur(d))),
        }
    }

    /// Runs `f` with the raw `lua_State` on top of the current thread's stack,
    /// converting pushed arguments and popped results through the facade traits.
    ///
    /// # Safety
    /// `f` must leave values it wants returned on top of the stack and not
    /// corrupt the Lua stack below the arguments.
    pub unsafe fn exec_raw<R: FromLuaMulti>(
        &self,
        args: impl IntoLuaMulti,
        f: impl FnOnce(*mut ffi::lua_State),
    ) -> Result<R> {
        let _g = self.enter();
        match self {
            Lua::Mlua(m) => {
                let mv = args.into_lua_multi(self)?;
                let m_args = IntoMluaMulti(mv);
                let out: FromMluaMulti<R> = m.exec_raw(m_args, |s| f(s)).map_err(Error::from)?;
                Ok(out.0)
            }
            Lua::Luaur(l) => {
                let mv = args.into_lua_multi(self)?;
                let l_args = IntoLuaurMulti(mv);
                let out: FromLuaurMulti<R> = l
                    .exec_raw(l_args, |s| f(s.cast()))
                    .map_err(Error::from)?;
                Ok(out.0)
            }
        }
    }

    // -------------------------------------------- mlua raw-state extensions
    // Used by `runtime_routes` / `ltypes` raw fast paths (installed on mlua).

    /// # Safety
    /// `state` must be a running thread of this Lua.
    #[doc(hidden)]
    pub unsafe fn with_current_state<R>(&self, state: *mut ffi::lua_State, f: impl FnOnce() -> R) -> R {
        let _g = self.enter();
        match self {
            Lua::Mlua(m) => m.with_current_state(state, f),
            Lua::Luaur(l) => l.with_current_state(state.cast(), f),
        }
    }

    /// # Safety
    /// `state` must be a running thread of this Lua with free stack slots.
    #[doc(hidden)]
    pub unsafe fn push_userdata_unref<T: UserData + 'static>(
        &self,
        state: *mut ffi::lua_State,
        data: T,
    ) -> Result<bool> {
        record_bridged_type::<T>();
        match self {
            Lua::Mlua(m) => m.push_userdata_unref(state, Ud(data)).map_err(Error::from),
            Lua::Luaur(l) => {
                let ud = l.create_userdata(Ud(data)).map_err(Error::from)?;
                // Push directly onto `state`: `exec_raw` resets `state`'s top to
                // `base` on return, erasing the value `raw_swap` just returned.
                Ok(unsafe { ud.push_onto_state(state.cast()) })
            }
        }
    }

    /// # Safety
    /// `state` is a running thread of this Lua.
    #[doc(hidden)]
    pub unsafe fn userdata_type_at(&self, state: *mut ffi::lua_State, idx: std::os::raw::c_int) -> Option<TypeId> {
        match self {
            Lua::Mlua(m) => m.userdata_type_at(state, idx).map(unbridged_type_id),
            Lua::Luaur(l) => l.with_current_state(state.cast(), || {
                match luaur_rt::value_from_stack(l, idx) {
                    Ok(luaur_rt::Value::UserData(u)) => u.type_id().map(unbridged_type_id),
                    _ => None,
                }
            }),
        }
    }

    /// # Safety
    /// The value at `idx` of `state` is a userdata of type `T`.
    #[doc(hidden)]
    pub unsafe fn userdata_copy_of<T: UserData + Copy + 'static>(
        &self,
        state: *mut ffi::lua_State,
        idx: std::os::raw::c_int,
    ) -> Option<T> {
        match self {
            Lua::Mlua(m) => m.userdata_copy_of::<Ud<T>>(state, idx).map(|u| u.0),
            Lua::Luaur(l) => l.with_current_state(state.cast(), || {
                let Ok(luaur_rt::Value::UserData(u)) = luaur_rt::value_from_stack(l, idx) else {
                    return None;
                };
                if u.is::<Ud<T>>() {
                    u.borrow::<Ud<T>>().ok().map(|r| r.0)
                } else {
                    u.borrow::<T>().ok().map(|r| *r)
                }
            }),
        }
    }

    /// # Safety
    /// `state` must be a running thread of this Lua with two free stack slots.
    #[doc(hidden)]
    pub unsafe fn peek_userdata_copy<T: UserData + Copy + 'static>(
        &self,
        state: *mut ffi::lua_State,
        idx: std::os::raw::c_int,
    ) -> Option<T> {
        match self {
            // Checks the registered metatable before touching UserDataStorage:
            // calling userdata_copy_of directly reinterpreted foreign userdata
            // (e.g. Color3 in Vector2.__mul) and panicked on raw non-mlua userdata.
            Lua::Mlua(m) => unsafe { m.peek_userdata_copy::<Ud<T>>(state, idx).map(|u| u.0) },
            Lua::Luaur(_) => unsafe { self.userdata_copy_of::<T>(state, idx) },
        }
    }
}

fn force_borrow_error() -> std::cell::BorrowError {
    let c = std::cell::RefCell::new(0u8);
    let _hold = c.borrow_mut();
    c.try_borrow().unwrap_err()
}
fn force_borrow_mut_error() -> std::cell::BorrowMutError {
    let c = std::cell::RefCell::new(0u8);
    let _hold = c.borrow();
    c.try_borrow_mut().unwrap_err()
}

pub trait LuaType: 'static {}
impl LuaType for Vector {}

#[derive(Clone)]
pub enum WeakLua {
    Mlua(mlua_c::WeakLua),
    Luaur(luaur_rt::WeakLua),
}

impl WeakLua {
    #[track_caller]
    pub fn upgrade(&self) -> Lua {
        match self {
            WeakLua::Mlua(w) => Lua::Mlua(w.upgrade()),
            WeakLua::Luaur(w) => Lua::Luaur(w.upgrade()),
        }
    }
    pub fn try_upgrade(&self) -> Option<Lua> {
        match self {
            WeakLua::Mlua(w) => w.try_upgrade().map(Lua::Mlua),
            WeakLua::Luaur(w) => w.try_upgrade().map(Lua::Luaur),
        }
    }
}

pub enum AppDataRef<'a, T: 'static> {
    Mlua(mlua_c::AppDataRef<'a, T>),
    Luaur(luaur_rt::AppDataRef<T>, std::marker::PhantomData<&'a T>),
}
impl<T: 'static> Deref for AppDataRef<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        match self {
            AppDataRef::Mlua(r) => r,
            AppDataRef::Luaur(r, _) => r,
        }
    }
}
impl<T: 'static + fmt::Debug> fmt::Debug for AppDataRef<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

pub enum AppDataRefMut<'a, T: 'static> {
    Mlua(mlua_c::AppDataRefMut<'a, T>),
    Luaur(luaur_rt::AppDataRefMut<T>, std::marker::PhantomData<&'a mut T>),
}
impl<T: 'static> Deref for AppDataRefMut<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        match self {
            AppDataRefMut::Mlua(r) => r,
            AppDataRefMut::Luaur(r, _) => r,
        }
    }
}
impl<T: 'static> DerefMut for AppDataRefMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        match self {
            AppDataRefMut::Mlua(r) => r,
            AppDataRefMut::Luaur(r, _) => r,
        }
    }
}
impl<T: 'static + fmt::Debug> fmt::Debug for AppDataRefMut<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

pub enum RegistryKey {
    Mlua(mlua_c::RegistryKey),
    Luaur(luaur_rt::RegistryKey),
}
impl RegistryKey {
    /// Returns the underlying Lua registry reference of this `RegistryKey`
    /// (matches `mlua::RegistryKey::id`).
    #[inline(always)]
    pub fn id(&self) -> std::ffi::c_int {
        match self {
            RegistryKey::Mlua(k) => k.id(),
            RegistryKey::Luaur(k) => k.id(),
        }
    }
}
impl fmt::Debug for RegistryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegistryKey::Mlua(k) => k.fmt(f),
            RegistryKey::Luaur(k) => k.fmt(f),
        }
    }
}
impl PartialEq for RegistryKey {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (RegistryKey::Mlua(a), RegistryKey::Mlua(b)) => a == b,
            (RegistryKey::Luaur(a), RegistryKey::Luaur(b)) => a == b,
            _ => false,
        }
    }
}
impl Eq for RegistryKey {}
impl Hash for RegistryKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            RegistryKey::Mlua(k) => k.hash(state),
            RegistryKey::Luaur(k) => k.hash(state),
        }
    }
}

pub type InterruptProc = unsafe extern "C-unwind" fn(*mut ffi::lua_State, std::ffi::c_int);

// Raw C++ Luau hooks enter `Backend::Mlua` symmetrically with the luaur shims
// below: otherwise an mlua VM dropped or stepped while a luaur guard is active
// on the thread would run its hook under `ACTIVE_BACKEND == Luaur`.
mod mlua_userthread_shim {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static HOOK: AtomicUsize = AtomicUsize::new(0);
    pub(super) fn install(
        f: unsafe extern "C-unwind" fn(*mut crate::ffi::lua_State, *mut crate::ffi::lua_State),
    ) {
        HOOK.store(f as usize, Ordering::Release);
    }
    pub(super) unsafe extern "C-unwind" fn dispatch(
        parent: *mut crate::ffi::lua_State,
        child: *mut crate::ffi::lua_State,
    ) {
        let _g = crate::state::BackendGuard::enter(crate::Backend::Mlua);
        let p = HOOK.load(Ordering::Acquire);
        if p != 0 {
            let f: unsafe extern "C-unwind" fn(*mut crate::ffi::lua_State, *mut crate::ffi::lua_State) =
                unsafe { std::mem::transmute(p) };
            unsafe { f(parent, child) };
        }
    }
}

mod mlua_useratom_shim {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static HOOK: AtomicUsize = AtomicUsize::new(0);
    pub(super) fn install(
        f: unsafe extern "C-unwind" fn(
            *mut crate::ffi::lua_State,
            *const std::ffi::c_char,
            usize,
        ) -> i16,
    ) {
        HOOK.store(f as usize, Ordering::Release);
    }
    pub(super) unsafe extern "C-unwind" fn dispatch(
        l: *mut crate::ffi::lua_State,
        s: *const std::ffi::c_char,
        len: usize,
    ) -> i16 {
        let _g = crate::state::BackendGuard::enter(crate::Backend::Mlua);
        let p = HOOK.load(Ordering::Acquire);
        if p != 0 {
            let f: unsafe extern "C-unwind" fn(
                *mut crate::ffi::lua_State,
                *const std::ffi::c_char,
                usize,
            ) -> i16 = unsafe { std::mem::transmute(p) };
            unsafe { f(l, s, len) }
        } else {
            -1
        }
    }
}

mod luaur_userthread_shim {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static HOOK: AtomicUsize = AtomicUsize::new(0);
    pub(super) fn install(f: unsafe extern "C-unwind" fn(*mut crate::ffi::lua_State, *mut crate::ffi::lua_State)) {
        HOOK.store(f as usize, Ordering::Release);
    }
    pub(super) unsafe extern "C" fn dispatch(
        parent: *mut luaur_vm::type_aliases::lua_state::lua_State,
        child: *mut luaur_vm::type_aliases::lua_state::lua_State,
    ) {
        let _g = crate::state::BackendGuard::enter(crate::Backend::Luaur);
        let p = HOOK.load(Ordering::Acquire);
        if p != 0 {
            let f: unsafe extern "C-unwind" fn(*mut crate::ffi::lua_State, *mut crate::ffi::lua_State) =
                std::mem::transmute(p);
            f(parent.cast(), child.cast());
        }
    }
}

mod luaur_useratom_shim {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static HOOK: AtomicUsize = AtomicUsize::new(0);
    pub(super) fn install(
        f: unsafe extern "C-unwind" fn(*mut crate::ffi::lua_State, *const std::ffi::c_char, usize) -> i16,
    ) {
        HOOK.store(f as usize, Ordering::Release);
    }
    pub(super) unsafe extern "C" fn dispatch(
        l: *mut luaur_vm::type_aliases::lua_state::lua_State,
        s: *const std::ffi::c_char,
        len: usize,
    ) -> i16 {
        let _g = crate::state::BackendGuard::enter(crate::Backend::Luaur);
        let p = HOOK.load(Ordering::Acquire);
        if p != 0 {
            let f: unsafe extern "C-unwind" fn(
                *mut crate::ffi::lua_State,
                *const std::ffi::c_char,
                usize,
            ) -> i16 = std::mem::transmute(p);
            f(l.cast(), s, len)
        } else {
            -1
        }
    }
}

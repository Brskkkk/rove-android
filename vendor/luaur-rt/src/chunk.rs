//! The [`Chunk`] builder returned by [`Lua::load`]. Mirrors `mlua::Chunk`.
//!
//! Compilation reuses the same machinery as the umbrella `luaur` crate's
//! `compile`/`eval` helpers: source -> `luaur_compiler::compile` -> bytecode ->
//! `luau_load` -> a Lua function on the stack -> `lua_pcall`.

use crate::error::{Error, Result};
use crate::function::Function;
use crate::state::Lua;
use crate::sys::*;
use crate::traits::FromLuaMulti;

use luaur_ast::records::parse_options::ParseOptions;
use luaur_bytecode::records::bytecode_encoder::BytecodeEncoder;
use luaur_compiler::functions::compile::compile as compiler_compile;
use luaur_compiler::records::compile_options::CompileOptions;

/// No-op bytecode encoder (same as the umbrella crate's `NoopEncoder`).
struct NoopEncoder;
impl BytecodeEncoder for NoopEncoder {
    fn encode(&mut self, _data: &mut [u32]) {}
}

/// A not-yet-executed piece of Lua source.
///
/// Mirrors `mlua::Chunk`. Produced by [`Lua::load`]; finalized with
/// [`Chunk::exec`], [`Chunk::eval`], or [`Chunk::into_function`].
pub struct Chunk {
    pub(crate) lua: Lua,
    pub(crate) source: Vec<u8>,
    pub(crate) name: String,
    /// Optional environment table applied to the loaded function. Mirrors the
    /// per-chunk environment set by `mlua::Chunk::set_environment`.
    pub(crate) environment: Option<crate::table::Table>,
    /// Optional per-chunk compiler. Mirrors `mlua::Chunk::set_compiler`. When
    /// `None`, the VM-default compiler (`Lua::set_compiler`) is used, falling
    /// back to luaur's default options.
    pub(crate) compiler: Option<crate::compiler::Compiler>,
    pub(crate) mode: Option<ChunkMode>,
}

impl Chunk {
    /// Override the chunk name shown in error messages / tracebacks.
    ///
    /// Mirrors `mlua::Chunk::set_name`.
    pub fn set_name(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.name = if name.starts_with(['=', '@']) {
            name
        } else {
            format!("@{name}")
        };
        self
    }

    /// Set the environment (globals table) the loaded chunk runs in.
    ///
    /// Mirrors `mlua::Chunk::set_environment`. Applied to the function produced
    /// by [`Chunk::into_function`] / [`Chunk::exec`] / [`Chunk::eval`].
    pub fn set_environment(mut self, env: crate::table::Table) -> Self {
        self.environment = Some(env);
        self
    }

    /// Set the [`Compiler`](crate::Compiler) used to compile this chunk.
    /// Mirrors `mlua::Chunk::set_compiler`.
    pub fn set_compiler(mut self, compiler: crate::compiler::Compiler) -> Self {
        self.compiler = Some(compiler);
        self
    }

    /// Compile the chunk and call it with `args`, converting the result to `R`.
    /// Mirrors `mlua::Chunk::call`.
    pub fn call<R: FromLuaMulti>(self, args: impl crate::traits::IntoLuaMulti) -> Result<R> {
        self.into_function()?.call::<R>(args)
    }

    /// Treat the input as text source or precompiled Luau bytecode.
    pub fn set_mode(mut self, mode: ChunkMode) -> Self {
        self.mode = Some(mode);
        self
    }

    /// The chunk name used for error messages / tracebacks.
    ///
    /// Mirrors `mlua::Chunk::name`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Compile the source to bytecode (or return a [`Error::SyntaxError`]).
    fn compile(&self) -> Result<Vec<u8>> {
        // Pick the effective compiler: a per-chunk one wins over the VM-default
        // one (`Lua::set_compiler`); otherwise use luaur's default options.
        let effective = self.compiler.clone().or_else(|| self.lua.vm_compiler());
        let mut scratch: Vec<*const core::ffi::c_char> = Vec::new();
        let options = match &effective {
            Some(c) => c.to_options(&mut scratch),
            None => CompileOptions::default(),
        };
        let parse_options = ParseOptions::default();
        let mut encoder = NoopEncoder;
        let owned = String::from_utf8_lossy(&self.source).into_owned();
        let blob = compiler_compile(
            &owned,
            &options,
            &parse_options,
            &mut encoder as *mut dyn BytecodeEncoder,
        );
        let bytes = blob.into_bytes();
        // A leading 0 byte is the compiler's error marker.
        if bytes.first() == Some(&0u8) {
            let message = String::from_utf8_lossy(&bytes[1..]).into_owned();
            // Luau reports a syntax error caused by hitting end-of-input (an
            // unterminated block/expression) with a "got <eof>" suffix; mlua
            // surfaces that as `incomplete_input: true` so a REPL can keep
            // reading. Detect it the same way.
            let incomplete_input = message.contains("<eof>");
            return Err(Error::SyntaxError {
                message,
                incomplete_input,
            });
        }
        let mut bytes = bytes;
        crate::compiler::strip_inlinable_cost_flags(&mut bytes);
        Ok(bytes)
    }

    /// Load the compiled chunk and leave the resulting function on top of the
    /// stack, returning a [`Function`] handle.
    ///
    /// Mirrors `mlua::Chunk::into_function`.
    pub fn into_function(self) -> Result<Function> {
        let mut bytecode = if matches!(self.mode, Some(ChunkMode::Binary)) {
            self.source.clone()
        } else {
            self.compile()?
        };
        // Also sanitize caller-supplied v12+ binary chunks (cached or dumped
        // bytecode may carry LPF_INLINABLE + 64-bit cost from luaur-compiler).
        crate::compiler::strip_inlinable_cost_flags(&mut bytecode);
        let state = self.lua.state();
        unsafe {
            let chunkname = std::ffi::CString::new(self.name.clone())
                .unwrap_or_else(|_| std::ffi::CString::new("=chunk").unwrap());
            // Pass the chunk's environment as `luau_load`'s `env` stack index,
            // not 0 + set_environment afterwards: Luau resolves fastcall
            // imports (math.sin, CFrame.new) through `env` at load time.
            let base = lua_gettop(state);
            let env_idx = if let Some(env) = &self.environment {
                env.reference.push();
                base + 1
            } else {
                0
            };
            // rustudio safe-import parity (vendor/luau0-src lvmload.cpp:176):
            // `luaur`'s `resolve_import_safe` checks `(*L).gt.safeenv` and its
            // `ResolveImport::run` resolves against `(*L).gt`, ignoring the
            // `env` argument passed to `luau_load`. mlua loads every chunk on
            // the main thread (whose globals are not `safeenv`) with an explicit
            // per-script env, so without pointing `gt` at `envt` for the duration
            // of `luau_load`, every `math.sin` / `CFrame.new` import resolves to
            // nil on luaur. `luau_load` cannot yield; restore `gt` right after.
            struct GtGuard {
                l: *mut lua_State,
                saved: *mut luaur_vm::records::lua_table::LuaTable,
            }
            impl Drop for GtGuard {
                fn drop(&mut self) {
                    unsafe { (*self.l).gt = self.saved };
                }
            }
            let mut gt_guard = None;
            if env_idx != 0 {
                use luaur_vm::{hvalue, ttistable};
                let env_obj = luaur_vm::functions::index_2_addr::index2addr(state, env_idx);
                if ttistable!(env_obj) {
                    let saved = (*state).gt;
                    (*state).gt = hvalue!(env_obj);
                    gt_guard = Some(GtGuard { l: state, saved });
                }
            }
            let rc = luau_load(
                state,
                chunkname.as_ptr(),
                bytecode.as_ptr() as *const c_char,
                bytecode.len(),
                env_idx,
            );
            drop(gt_guard);
            if env_idx != 0 {
                luaur_vm::functions::lua_remove::lua_remove(state, env_idx);
            }
            // rustudio load-error parity (vendor/luau0-src lvmload.cpp:913):
            // `luaur`'s `luau_load` catches a non-OOM `luaD_throw` from
            // `LoadContext::run` (e.g. "table index is nil" in a constant table)
            // and still returns `ctx.result == 0` with a non-function on the
            // stack. Treat any non-function result as a load failure with
            // `chunkid: message`, never handing a non-closure to JIT/ref.
            let ok = rc == 0
                && lua_gettop(state) == base + 1
                && luaur_vm::functions::lua_type::lua_type(state, -1)
                    == luaur_vm::enums::lua_type::lua_Type::LUA_TFUNCTION as i32;
            if !ok {
                let what = if rc == 0 {
                    "malformed bytecode".to_owned()
                } else if lua_gettop(state) > base {
                    let mut len = 0usize;
                    let s = luaur_vm::functions::lua_tolstring::lua_tolstring(state, -1, &mut len);
                    if s.is_null() {
                        "malformed bytecode".to_owned()
                    } else {
                        String::from_utf8_lossy(core::slice::from_raw_parts(
                            s as *const u8,
                            len,
                        ))
                        .into_owned()
                    }
                } else {
                    "malformed bytecode".to_owned()
                };
                lua_settop(state, base);
                let mut chunkbuf = [0 as core::ffi::c_char; 60]; // LUA_IDSIZE (c_char is u8 on Android, i8 on Linux)
                let name_ptr = chunkname.as_ptr();
                let name_len = chunkname.as_bytes().len();
                let chunkid = luaur_vm::functions::lua_o_chunkid::lua_o_chunkid(
                    chunkbuf.as_mut_ptr(),
                    chunkbuf.len(),
                    name_ptr,
                    name_len,
                );
                let chunkid = if chunkid.is_null() {
                    self.name.clone()
                } else {
                    std::ffi::CStr::from_ptr(chunkid).to_string_lossy().into_owned()
                };
                let msg = format!("{chunkid}: {what}");
                return Err(if what == "not enough memory" {
                    Error::MemoryError(msg)
                } else {
                    Error::RuntimeError(msg)
                });
            }
            #[cfg(feature = "native-codegen")]
            if self.lua.jit_enabled()
                && luaur_code_gen::functions::luau_codegen_supported::luau_codegen_supported() != 0
            {
                // Same policy as mlua `luau-jit` (`Chunk::into_function`): only
                // `--!native` modules / `@native` functions are AOT-compiled;
                // everything else runs on the interpreter first.
                use luaur_code_gen::enums::code_gen_flags::CodeGenFlags;
                use luaur_code_gen::records::compilation_options::CompilationOptions;
                let opts = CompilationOptions {
                    flags: CodeGenFlags::CodeGen_OnlyNativeModules as u32,
                    ..CompilationOptions::default()
                };
                let _ = luaur_code_gen::functions::compile_internal::compile_internal(
                    &None,
                    state,
                    -1,
                    &opts,
                    core::ptr::null_mut(),
                );
            }
            let func = Function::from_ref(self.lua.pop_ref());
            lua_settop(state, base);
            Ok(func)
        }
    }

    /// Statically type-check this chunk's source against the owning [`Lua`]'s
    /// accumulated host definitions (the `typecheck` feature).
    ///
    /// Returns `Ok(())` when the source type-checks clean, or
    /// [`Error::TypeError`](crate::Error::TypeError) carrying the structured
    /// diagnostics otherwise. Because Luau is dynamically typed, the check is
    /// advisory — it composes with `?` ahead of [`Chunk::exec`] / [`Chunk::eval`]
    /// without changing what running the chunk does:
    ///
    /// ```
    /// # #[cfg(feature = "typecheck")] {
    /// # use luaur_rt::Lua;
    /// let lua = Lua::new();
    /// let c = lua.load("local x: number = 1\nreturn x");
    /// c.check().unwrap();
    /// # }
    /// ```
    #[cfg(feature = "typecheck")]
    #[cfg_attr(docsrs, doc(cfg(feature = "typecheck")))]
    pub fn check(&self) -> Result<()> {
        self.lua.check(&String::from_utf8_lossy(&self.source))
    }

    /// Run the chunk for its side effects, discarding return values.
    ///
    /// Mirrors `mlua::Chunk::exec`.
    pub fn exec(self) -> Result<()> {
        let f = self.into_function()?;
        f.call::<()>(())
    }

    /// Run the chunk and convert its return value(s) to `R`.
    ///
    /// Mirrors `mlua::Chunk::eval`. Like the Lua REPL (and mlua), the source is
    /// first tried as an *expression* (by prepending `return `); if that
    /// compiles it is used, otherwise the chunk is run as a statement block.
    /// This is what lets `lua.load("coroutine.create(f)").eval::<Thread>()` and
    /// `lua.load("function() ... end").eval::<Function>()` work.
    pub fn eval<R: FromLuaMulti>(self) -> Result<R> {
        if matches!(self.mode, Some(ChunkMode::Binary)) {
            return self.into_function()?.call::<R>(());
        }
        // Try the expression form first.
        let mut source = b"return ".to_vec();
        source.extend_from_slice(&self.source);
        let expr = Chunk {
            lua: self.lua.clone(),
            source,
            name: self.name.clone(),
            environment: self.environment.clone(),
            compiler: self.compiler.clone(),
            mode: self.mode,
        };
        if let Ok(f) = expr.into_function() {
            return f.call::<R>(());
        }
        // Fall back to statement-block mode.
        let f = self.into_function()?;
        f.call::<R>(())
    }

    /// Asynchronously load the chunk and call it with `args` (the `async`
    /// feature). Mirrors `mlua::Chunk::call_async`.
    #[cfg(feature = "async")]
    #[cfg_attr(docsrs, doc(cfg(feature = "async")))]
    pub async fn call_async<R>(self, args: impl crate::traits::IntoLuaMulti) -> Result<R>
    where
        R: FromLuaMulti,
    {
        self.into_function()?.call_async(args).await
    }

    /// Asynchronously run the chunk for its side effects (the `async` feature).
    /// Mirrors `mlua::Chunk::exec_async`.
    #[cfg(feature = "async")]
    #[cfg_attr(docsrs, doc(cfg(feature = "async")))]
    pub async fn exec_async(self) -> Result<()> {
        self.call_async(()).await
    }

    /// Asynchronously evaluate the chunk as an expression (or block) and convert
    /// the result to `R` (the `async` feature). Mirrors `mlua::Chunk::eval_async`.
    ///
    /// Like [`Chunk::eval`], the source is first tried as an expression (by
    /// prepending `return `); if that compiles it is driven, otherwise the chunk
    /// runs as a statement block.
    #[cfg(feature = "async")]
    #[cfg_attr(docsrs, doc(cfg(feature = "async")))]
    pub async fn eval_async<R>(self) -> Result<R>
    where
        R: FromLuaMulti,
    {
        // Try the expression form first (mirrors `eval`).
        let mut source = b"return ".to_vec();
        source.extend_from_slice(&self.source);
        let expr = Chunk {
            lua: self.lua.clone(),
            source,
            name: self.name.clone(),
            environment: self.environment.clone(),
            compiler: self.compiler.clone(),
            mode: self.mode,
        };
        if let Ok(f) = expr.into_function() {
            return f.call_async::<R>(()).await;
        }
        let f = self.into_function()?;
        f.call_async::<R>(()).await
    }
}

/// How a chunk's bytes are interpreted. Mirrors `mlua::ChunkMode`. luaur-rt
/// always loads text source, so this exists for signature parity with
/// [`Chunk::set_mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkMode {
    /// Text source (the default and only supported mode here).
    Text,
    /// Precompiled bytecode (not supported by luaur-rt's high-level loader).
    Binary,
}

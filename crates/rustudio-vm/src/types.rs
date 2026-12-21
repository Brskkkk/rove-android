//! Shared enums and debug info records: `MetaMethod`, `ThreadStatus`, `VmState`, `FunctionInfo`, `Debug`.

use crate::Function;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MetaMethod {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Unm,
    IDiv,
    Concat,
    Len,
    Eq,
    Lt,
    Le,
    Index,
    NewIndex,
    Call,
    ToString,
    Iter,
    Type,
    Metatable,
    Mode,
    Gc,
    Namecall,
}

impl MetaMethod {
    pub const fn name(self) -> &'static str {
        match self {
            MetaMethod::Add => "__add",
            MetaMethod::Sub => "__sub",
            MetaMethod::Mul => "__mul",
            MetaMethod::Div => "__div",
            MetaMethod::Mod => "__mod",
            MetaMethod::Pow => "__pow",
            MetaMethod::Unm => "__unm",
            MetaMethod::IDiv => "__idiv",
            MetaMethod::Concat => "__concat",
            MetaMethod::Len => "__len",
            MetaMethod::Eq => "__eq",
            MetaMethod::Lt => "__lt",
            MetaMethod::Le => "__le",
            MetaMethod::Index => "__index",
            MetaMethod::NewIndex => "__newindex",
            MetaMethod::Call => "__call",
            MetaMethod::ToString => "__tostring",
            MetaMethod::Iter => "__iter",
            MetaMethod::Type => "__type",
            MetaMethod::Metatable => "__metatable",
            MetaMethod::Mode => "__mode",
            MetaMethod::Gc => "__gc",
            MetaMethod::Namecall => "__namecall",
        }
    }


}

impl From<MetaMethod> for String {
    fn from(m: MetaMethod) -> Self {
        m.name().to_owned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThreadStatus {
    Resumable,
    Running,
    Normal,
    Finished,
    Error,
}

impl From<mlua_c::thread::ThreadStatus> for ThreadStatus {
    fn from(s: mlua_c::thread::ThreadStatus) -> Self {
        match s {
            mlua_c::thread::ThreadStatus::Resumable => ThreadStatus::Resumable,
            mlua_c::thread::ThreadStatus::Running => ThreadStatus::Running,
            mlua_c::thread::ThreadStatus::Normal => ThreadStatus::Normal,
            mlua_c::thread::ThreadStatus::Finished => ThreadStatus::Finished,
            mlua_c::thread::ThreadStatus::Error => ThreadStatus::Error,
        }
    }
}
impl From<luaur_rt::ThreadStatus> for ThreadStatus {
    fn from(s: luaur_rt::ThreadStatus) -> Self {
        match s {
            luaur_rt::ThreadStatus::Resumable => ThreadStatus::Resumable,
            luaur_rt::ThreadStatus::Running => ThreadStatus::Running,
            luaur_rt::ThreadStatus::Normal => ThreadStatus::Normal,
            luaur_rt::ThreadStatus::Finished => ThreadStatus::Finished,
            luaur_rt::ThreadStatus::Error => ThreadStatus::Error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmState {
    Continue,
    Yield,
}

#[derive(Debug, Clone, Default)]
pub struct FunctionInfo {
    pub name: Option<String>,
    pub source: Option<String>,
    pub short_src: Option<String>,
    pub line_defined: Option<i64>,
    pub last_line_defined: Option<i64>,
    pub what: String,
    pub num_upvalues: u8,
    pub num_params: u8,
    pub is_vararg: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DebugEvent;

#[derive(Debug, Clone, Default)]
pub struct DebugNames<'a> {
    pub name: Option<std::borrow::Cow<'a, str>>,
    pub name_what: Option<&'a str>,
}

#[derive(Debug, Clone, Default)]
pub struct DebugSource<'a> {
    pub source: Option<std::borrow::Cow<'a, str>>,
    pub short_src: Option<std::borrow::Cow<'a, str>>,
    pub what: &'a str,
    pub line_defined: Option<usize>,
    pub last_line_defined: Option<usize>,
}

/// One stack frame inspected by `Lua::inspect_stack`.
/// Owned snapshot of one stack frame inspected by `Lua::inspect_stack`.
pub struct Debug {
    function: Option<Function>,
    name: Option<String>,
    name_what: Option<&'static str>,
    what: &'static str,
    source: Option<String>,
    short_src: Option<String>,
    current_line: Option<usize>,
    line_defined: Option<usize>,
    last_line_defined: Option<usize>,
}

impl Debug {
    pub(crate) fn from_mlua(d: &mlua_c::debug::Debug<'_>) -> Self {
        let src = d.source();
        let names = d.names();
        Debug {
            function: (src.what != "C" && src.what != "?").then(|| Function::Mlua(d.function())),
            name: names.name.map(|s| s.into_owned()),
            name_what: names.name_what,
            what: src.what,
            source: src.source.map(|s| s.into_owned()),
            short_src: src.short_src.map(|s| s.into_owned()),
            current_line: d.current_line(),
            line_defined: src.line_defined,
            last_line_defined: src.last_line_defined,
        }
    }

    pub(crate) fn from_luaur(d: luaur_rt::Debug) -> Self {
        Debug {
            function: d.function().map(Function::Luaur),
            name: d.name().map(str::to_owned),
            name_what: None,
            what: match d.what() {
                luaur_rt::DebugWhat::Lua => "Lua",
                luaur_rt::DebugWhat::C => "C",
                luaur_rt::DebugWhat::Main => "main",
                luaur_rt::DebugWhat::Unknown => "?",
            },
            source: d.source().map(str::to_owned),
            short_src: d.short_src().map(str::to_owned),
            current_line: d.current_line().and_then(|v| usize::try_from(v).ok()),
            line_defined: d.line_defined().and_then(|v| usize::try_from(v).ok()),
            last_line_defined: None,
        }
    }

    pub fn function(&self) -> Function {
        self.function
            .clone()
            .expect("stack frame has no Lua function")
    }

    /// The frame's Lua function, if it has one (C frames have none): the
    /// non-panicking counterpart of [`Debug::function`] for stack walks
    /// that must skip C frames (e.g. `running_script`, which can be
    /// reached from Rust-originated stores with only C frames below).
    pub fn lua_function(&self) -> Option<Function> {
        self.function.clone()
    }

    pub fn source(&self) -> DebugSource<'_> {
        DebugSource {
            source: self.source.as_deref().map(std::borrow::Cow::Borrowed),
            short_src: self.short_src.as_deref().map(std::borrow::Cow::Borrowed),
            what: self.what,
            line_defined: self.line_defined,
            last_line_defined: self.last_line_defined,
        }
    }

    pub fn names(&self) -> DebugNames<'_> {
        DebugNames {
            name: self.name.as_deref().map(std::borrow::Cow::Borrowed),
            name_what: self.name_what,
        }
    }

    pub fn current_line(&self) -> Option<usize> {
        self.current_line
    }

    pub fn event(&self) -> DebugEvent {
        DebugEvent
    }
    pub fn is_tail_call(&self) -> bool {
        false
    }
}

impl From<mlua_c::function::FunctionInfo> for FunctionInfo {
    fn from(i: mlua_c::function::FunctionInfo) -> Self {
        FunctionInfo {
            name: i.name,
            source: i.source,
            short_src: i.short_src,
            line_defined: i.line_defined.map(|v| v as i64),
            last_line_defined: i.last_line_defined.map(|v| v as i64),
            what: i.what.to_string(),
            num_upvalues: i.num_upvalues,
            num_params: i.num_params,
            is_vararg: i.is_vararg,
        }
    }
}

impl From<luaur_rt::FunctionInfo> for FunctionInfo {
    fn from(i: luaur_rt::FunctionInfo) -> Self {
        FunctionInfo {
            name: i.name,
            source: i.source,
            short_src: i.short_src,
            line_defined: i.line_defined,
            last_line_defined: i.last_line_defined,
            what: i.what,
            num_upvalues: i.num_upvalues,
            num_params: i.num_params,
            is_vararg: i.is_vararg,
        }
    }
}

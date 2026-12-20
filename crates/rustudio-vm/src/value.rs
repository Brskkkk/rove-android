//! [`Value`], inline [`Vector`] / [`LightUserData`], and borrowed string/byte views.

use std::fmt;
use std::ops::Deref;

use crate::{AnyUserData, Buffer, Error, Function, LuaString, Result, Table, Thread};

pub type Integer = i64;
pub type Number = f64;

/// Luau's inline 3-component vector value (identical layout on both VMs).
#[derive(Debug, Default, Clone, Copy, PartialEq, PartialOrd)]
pub struct Vector([f32; 3]);

impl Vector {
    #[inline]
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self([x, y, z])
    }
    #[inline]
    pub const fn zero() -> Self {
        Self([0.0; 3])
    }
    #[inline]
    pub const fn x(&self) -> f32 {
        self.0[0]
    }
    #[inline]
    pub const fn y(&self) -> f32 {
        self.0[1]
    }
    #[inline]
    pub const fn z(&self) -> f32 {
        self.0[2]
    }
    #[inline]
    pub fn from_mlua(v: mlua_c::Vector) -> Self {
        Self::new(v.x(), v.y(), v.z())
    }
    #[inline]
    pub fn to_mlua(self) -> mlua_c::Vector {
        mlua_c::Vector::new(self.0[0], self.0[1], self.0[2])
    }
    #[inline]
    pub fn from_luaur(v: luaur_rt::Vector) -> Self {
        Self::new(v.x(), v.y(), v.z())
    }
    #[inline]
    pub fn to_luaur(self) -> luaur_rt::Vector {
        luaur_rt::Vector::new(self.0[0], self.0[1], self.0[2])
    }
}

impl fmt::Display for Vector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "vector({}, {}, {})", self.x(), self.y(), self.z())
    }
}

/// A raw host pointer visible to Lua as `lightuserdata`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LightUserData(pub *mut std::ffi::c_void);

impl LightUserData {
    pub fn null() -> Self {
        Self(std::ptr::null_mut())
    }
    pub fn is_null(&self) -> bool {
        self.0.is_null()
    }
}

/// A Lua value on either backend. Reference variants wrap the backend handle
/// directly (no Lua allocation or registry churn on conversion).
#[derive(Clone)]
#[non_exhaustive]
pub enum Value {
    Nil,
    Boolean(bool),
    LightUserData(LightUserData),
    Integer(Integer),
    Number(Number),
    Vector(Vector),
    String(LuaString),
    Table(Table),
    Function(Function),
    Thread(Thread),
    UserData(AnyUserData),
    Buffer(Buffer),
    Error(Box<Error>),
    Other,
}

pub use Value::Nil;

impl Default for Value {
    fn default() -> Self {
        Value::Nil
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Nil => write!(f, "Nil"),
            Value::Boolean(b) => f.debug_tuple("Boolean").field(b).finish(),
            Value::LightUserData(p) => f.debug_tuple("LightUserData").field(p).finish(),
            Value::Integer(n) => f.debug_tuple("Integer").field(n).finish(),
            Value::Number(n) => f.debug_tuple("Number").field(n).finish(),
            Value::Vector(v) => f.debug_tuple("Vector").field(v).finish(),
            Value::String(s) => f.debug_tuple("String").field(&s.to_string_lossy()).finish(),
            Value::Table(_) => write!(f, "Table({:p})", self.to_pointer()),
            Value::Function(_) => write!(f, "Function({:p})", self.to_pointer()),
            Value::Thread(_) => write!(f, "Thread({:p})", self.to_pointer()),
            Value::UserData(_) => write!(f, "UserData({:p})", self.to_pointer()),
            Value::Buffer(_) => write!(f, "Buffer({:p})", self.to_pointer()),
            Value::Error(e) => f.debug_tuple("Error").field(e).finish(),
            Value::Other => write!(f, "Other"),
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Nil, Value::Nil) => true,
            (Value::Boolean(a), Value::Boolean(b)) => a == b,
            (Value::Integer(a), Value::Integer(b)) => a == b,
            (Value::Number(a), Value::Number(b)) => a == b,
            (Value::Integer(a), Value::Number(b)) | (Value::Number(b), Value::Integer(a)) => {
                (*a as f64) == *b
                    && *b >= -9_223_372_036_854_775_808.0
                    && *b < 9_223_372_036_854_775_808.0
                    && (*b as i64) == *a
            }
            (Value::Vector(a), Value::Vector(b)) => a == b,
            (Value::LightUserData(a), Value::LightUserData(b)) => a.0 == b.0,
            (Value::String(a), Value::String(b)) => a == b,
            (Value::Table(a), Value::Table(b)) => a == b,
            (Value::Function(a), Value::Function(b)) => a == b,
            (Value::Thread(a), Value::Thread(b)) => a == b,
            (Value::UserData(a), Value::UserData(b)) => a == b,
            (Value::Buffer(a), Value::Buffer(b)) => a == b,
            // Matches mlua: Error/Other handles never compare equal here.
            (Value::Error(_), Value::Error(_)) | (Value::Other, Value::Other) => false,
            _ => false,
        }
    }
}

impl Value {
    #[inline]
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Nil => "nil",
            Value::Boolean(_) => "boolean",
            Value::LightUserData(_) => "userdata",
            Value::Integer(_) | Value::Number(_) => "number",
            Value::Vector(_) => "vector",
            Value::String(_) => "string",
            Value::Table(_) => "table",
            Value::Function(_) => "function",
            Value::Thread(_) => "thread",
            Value::UserData(_) => "userdata",
            Value::Buffer(_) => "buffer",
            Value::Error(_) => "error",
            Value::Other => "other",
        }
    }

    #[inline] pub fn is_nil(&self) -> bool { matches!(self, Value::Nil) }
    #[inline] pub fn is_boolean(&self) -> bool { matches!(self, Value::Boolean(_)) }
    #[inline] pub fn is_number(&self) -> bool { self.as_number().is_some() }
    #[inline] pub fn is_integer(&self) -> bool { matches!(self, Value::Integer(_)) }
    #[inline] pub fn is_string(&self) -> bool { matches!(self, Value::String(_)) }
    #[inline] pub fn is_table(&self) -> bool { matches!(self, Value::Table(_)) }
    #[inline] pub fn is_function(&self) -> bool { matches!(self, Value::Function(_)) }
    #[inline] pub fn is_thread(&self) -> bool { matches!(self, Value::Thread(_)) }
    #[inline] pub fn is_userdata(&self) -> bool { matches!(self, Value::UserData(_)) }
    #[inline] pub fn is_vector(&self) -> bool { matches!(self, Value::Vector(_)) }
    #[inline] pub fn is_buffer(&self) -> bool { matches!(self, Value::Buffer(_)) }
    #[inline] pub fn is_error(&self) -> bool { matches!(self, Value::Error(_)) }

    #[inline] pub fn as_boolean(&self) -> Option<bool> { if let Value::Boolean(v) = self { Some(*v) } else { None } }
    #[inline] pub fn as_integer(&self) -> Option<Integer> { if let Value::Integer(v) = self { Some(*v) } else { None } }
    #[inline] pub fn as_number(&self) -> Option<Number> {
        if let Value::Number(v) = self { Some(*v) } else { None }
    }
    #[inline] pub fn as_string(&self) -> Option<&LuaString> { if let Value::String(v) = self { Some(v) } else { None } }
    #[inline] pub fn as_table(&self) -> Option<&Table> { if let Value::Table(v) = self { Some(v) } else { None } }
    #[inline] pub fn as_function(&self) -> Option<&Function> { if let Value::Function(v) = self { Some(v) } else { None } }
    #[inline] pub fn as_thread(&self) -> Option<&Thread> { if let Value::Thread(v) = self { Some(v) } else { None } }
    #[inline] pub fn as_userdata(&self) -> Option<&AnyUserData> { if let Value::UserData(v) = self { Some(v) } else { None } }
    #[inline] pub fn as_vector(&self) -> Option<&Vector> { if let Value::Vector(v) = self { Some(v) } else { None } }
    #[inline] pub fn as_buffer(&self) -> Option<&Buffer> { if let Value::Buffer(v) = self { Some(v) } else { None } }
    #[inline] pub fn as_error(&self) -> Option<&Error> { if let Value::Error(v) = self { Some(v) } else { None } }
    #[inline] pub fn as_light_userdata(&self) -> Option<LightUserData> { if let Value::LightUserData(v) = self { Some(*v) } else { None } }

    #[inline] pub fn as_i32(&self) -> Option<i32> { self.as_integer().and_then(|v| i32::try_from(v).ok()) }
    #[inline] pub fn as_u32(&self) -> Option<u32> { self.as_integer().and_then(|v| u32::try_from(v).ok()) }
    #[inline] pub fn as_i64(&self) -> Option<i64> { self.as_integer() }
    #[inline] pub fn as_u64(&self) -> Option<u64> { self.as_integer().and_then(|v| u64::try_from(v).ok()) }
    #[inline] pub fn as_isize(&self) -> Option<isize> { self.as_integer().and_then(|v| isize::try_from(v).ok()) }
    #[inline] pub fn as_usize(&self) -> Option<usize> { self.as_integer().and_then(|v| usize::try_from(v).ok()) }
    #[inline] pub fn as_f32(&self) -> Option<f32> { match self { Value::Number(v) => Some(*v as f32), Value::Integer(v) => Some(*v as f32), _ => None } }
    #[inline] pub fn as_f64(&self) -> Option<f64> { match self { Value::Number(v) => Some(*v), Value::Integer(v) => Some(*v as f64), _ => None } }

    pub fn weak_lua(&self) -> Option<crate::WeakLua> {
        match self {
            Value::String(h) => Some(h.lua().weak()),
            Value::Table(h) => Some(h.weak_lua()),
            Value::Function(h) => Some(h.weak_lua()),
            Value::Thread(h) => Some(h.weak_lua()),
            Value::UserData(h) => Some(h.weak_lua()),
            Value::Buffer(h) => Some(h.lua().weak()),
            _ => None,
        }
    }

    pub fn to_pointer(&self) -> *const std::ffi::c_void {
        match self {
            Value::Nil | Value::Boolean(_) | Value::Integer(_) | Value::Number(_) | Value::Vector(_) | Value::Other => std::ptr::null(),
            Value::LightUserData(p) => p.0 as *const _,
            Value::String(h) => h.to_pointer(),
            Value::Table(h) => h.to_pointer(),
            Value::Function(h) => h.to_pointer(),
            Value::Thread(h) => h.to_pointer(),
            Value::UserData(h) => h.to_pointer(),
            Value::Buffer(h) => h.to_pointer(),
            Value::Error(e) => (&**e as *const Error).cast(),
        }
    }

    /// Lua `rawequal` / `__eq`-honoring equality across handles.
    pub fn equals(&self, other: &Value) -> Result<bool> {
        match (self, other) {
            (Value::String(a), Value::String(b)) => a.equals(b),
            (Value::Table(a), Value::Table(b)) => a.equals(b),
            (Value::Function(a), Value::Function(b)) => a.equals(b),
            (Value::Thread(a), Value::Thread(b)) => a.equals(b),
            (Value::UserData(a), Value::UserData(b)) => a.equals(b),
            (Value::Buffer(a), Value::Buffer(b)) => a.equals(b),
            _ => Ok(self == other),
        }
    }

    /// Metatable-aware `tostring` (like `mlua::Value::to_string`).
    pub fn to_string(&self) -> Result<String> {
        match self {
            Value::Nil => Ok("nil".into()),
            Value::Boolean(b) => Ok(b.to_string()),
            Value::Integer(n) => Ok(n.to_string()),
            Value::Number(n) => Ok(n.to_string()),
            Value::Vector(v) => Ok(v.to_string()),
            Value::String(s) => Ok(s.to_string_lossy()),
            Value::Function(f) => {
                let l = f.lua();
                let ts: Function = l.globals().raw_get("tostring")?;
                ts.call::<String>(self.clone())
            }
            Value::Table(t) => {
                let l = t.lua();
                let ts: Function = l.globals().raw_get("tostring")?;
                ts.call::<String>(self.clone())
            }
            Value::UserData(u) => {
                let l = u.lua();
                let ts: Function = l.globals().raw_get("tostring")?;
                ts.call::<String>(self.clone())
            }
            Value::Thread(_) => Ok(format!("thread: {:p}", self.to_pointer())),
            Value::Buffer(b) => Ok(format!("buffer: {:p}", b.to_pointer())),
            Value::LightUserData(p) => Ok(format!("userdata: {:p}", p.0)),
            Value::Error(e) => Ok(e.to_string()),
            Value::Other => Ok("other".into()),
        }
    }

    #[inline]
    pub fn from_mlua(v: mlua_c::Value) -> Self {
        match v {
            mlua_c::Value::Nil => Value::Nil,
            mlua_c::Value::Boolean(b) => Value::Boolean(b),
            mlua_c::Value::LightUserData(p) => Value::LightUserData(LightUserData(p.0)),
            mlua_c::Value::Integer(n) => Value::Integer(n as Integer),
            mlua_c::Value::Number(n) => Value::Number(n),
            mlua_c::Value::Vector(v) => Value::Vector(Vector::from_mlua(v)),
            mlua_c::Value::String(s) => Value::String(LuaString::Mlua(s)),
            mlua_c::Value::Table(t) => Value::Table(Table::Mlua(t)),
            mlua_c::Value::Function(f) => Value::Function(Function::Mlua(f)),
            mlua_c::Value::Thread(t) => Value::Thread(Thread::Mlua(t)),
            mlua_c::Value::UserData(u) => Value::UserData(AnyUserData::Mlua(u)),
            mlua_c::Value::Buffer(b) => Value::Buffer(Buffer::Mlua(b)),
            mlua_c::Value::Error(e) => Value::Error(Box::new(Error::from(*e))),
            _ => Value::Other,
        }
    }

    pub fn into_mlua(self) -> Result<mlua_c::Value> {
        Ok(match self {
            Value::Nil => mlua_c::Value::Nil,
            Value::Boolean(b) => mlua_c::Value::Boolean(b),
            Value::LightUserData(p) => mlua_c::Value::LightUserData(mlua_c::LightUserData(p.0)),
            Value::Integer(n) => mlua_c::Value::Integer(n as mlua_c::Integer),
            Value::Number(n) => mlua_c::Value::Number(n),
            Value::Vector(v) => mlua_c::Value::Vector(v.to_mlua()),
            Value::String(LuaString::Mlua(s)) => mlua_c::Value::String(s),
            Value::Table(Table::Mlua(t)) => mlua_c::Value::Table(t),
            Value::Function(Function::Mlua(f)) => mlua_c::Value::Function(f),
            Value::Thread(Thread::Mlua(t)) => mlua_c::Value::Thread(t),
            Value::UserData(AnyUserData::Mlua(u)) => mlua_c::Value::UserData(u),
            Value::Buffer(Buffer::Mlua(b)) => mlua_c::Value::Buffer(b),
            Value::Error(e) => mlua_c::Value::Error(Box::new(mlua_c::Error::from(*e))),
            Value::Other => mlua_c::Value::Nil,
            _ => return Err(Error::runtime("value belongs to a different VM backend")),
        })
    }

    #[inline]
    pub fn from_luaur(v: luaur_rt::Value) -> Self {
        match v {
            luaur_rt::Value::Nil => Value::Nil,
            luaur_rt::Value::Boolean(b) => Value::Boolean(b),
            luaur_rt::Value::LightUserData(p) => Value::LightUserData(LightUserData(p.0)),
            luaur_rt::Value::Integer(n) => Value::Integer(n),
            luaur_rt::Value::Number(n) => Value::Number(n),
            luaur_rt::Value::Vector(v) => Value::Vector(Vector::from_luaur(v)),
            luaur_rt::Value::String(s) => Value::String(LuaString::Luaur(s)),
            luaur_rt::Value::Table(t) => Value::Table(Table::Luaur(t)),
            luaur_rt::Value::Function(f) => Value::Function(Function::Luaur(f)),
            luaur_rt::Value::Thread(t) => Value::Thread(Thread::Luaur(t)),
            luaur_rt::Value::UserData(u) => Value::UserData(AnyUserData::Luaur(u)),
            luaur_rt::Value::Buffer(b) => Value::Buffer(Buffer::Luaur(b)),
            luaur_rt::Value::Error(e) => Value::Error(Box::new(Error::from(*e))),
        }
    }

    pub fn into_luaur(self) -> Result<luaur_rt::Value> {
        Ok(match self {
            Value::Nil => luaur_rt::Value::Nil,
            Value::Boolean(b) => luaur_rt::Value::Boolean(b),
            Value::LightUserData(p) => luaur_rt::Value::LightUserData(luaur_rt::LightUserData(p.0)),
            Value::Integer(n) => luaur_rt::Value::Integer(n),
            Value::Number(n) => luaur_rt::Value::Number(n),
            Value::Vector(v) => luaur_rt::Value::Vector(v.to_luaur()),
            Value::String(LuaString::Luaur(s)) => luaur_rt::Value::String(s),
            Value::Table(Table::Luaur(t)) => luaur_rt::Value::Table(t),
            Value::Function(Function::Luaur(f)) => luaur_rt::Value::Function(f),
            Value::Thread(Thread::Luaur(t)) => luaur_rt::Value::Thread(t),
            Value::UserData(AnyUserData::Luaur(u)) => luaur_rt::Value::UserData(u),
            Value::Buffer(Buffer::Luaur(b)) => luaur_rt::Value::Buffer(b),
            Value::Error(e) => luaur_rt::Value::Error(Box::new(luaur_rt::Error::from(*e))),
            Value::Other => luaur_rt::Value::Nil,
            _ => return Err(Error::runtime("value belongs to a different VM backend")),
        })
    }
}

/// Borrowed UTF-8 view over a Lua string (strong handle, like mlua 0.12).
pub enum BorrowedStr {
    Mlua(mlua_c::BorrowedStr),
    Luaur(String),
}

impl Deref for BorrowedStr {
    type Target = str;
    fn deref(&self) -> &str {
        match self {
            BorrowedStr::Mlua(s) => s,
            BorrowedStr::Luaur(s) => s,
        }
    }
}
impl std::borrow::Borrow<str> for BorrowedStr {
    fn borrow(&self) -> &str { self }
}
impl AsRef<str> for BorrowedStr {
    fn as_ref(&self) -> &str { self }
}
impl std::hash::Hash for BorrowedStr {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) { (**self).hash(state) }
}
impl fmt::Debug for BorrowedStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { (**self).fmt(f) }
}
impl fmt::Display for BorrowedStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { (**self).fmt(f) }
}
impl<T: AsRef<str>> PartialEq<T> for BorrowedStr {
    fn eq(&self, other: &T) -> bool { &**self == other.as_ref() }
}
impl Eq for BorrowedStr {}
impl<T: AsRef<str>> PartialOrd<T> for BorrowedStr {
    fn partial_cmp(&self, other: &T) -> Option<std::cmp::Ordering> { (**self).partial_cmp(other.as_ref()) }
}
impl Ord for BorrowedStr {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering { (**self).cmp(&**other) }
}

/// Borrowed byte view over a Lua string (strong handle, like mlua 0.12).
pub enum BorrowedBytes {
    Mlua(mlua_c::BorrowedBytes),
    Luaur(Vec<u8>),
}

impl Deref for BorrowedBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            BorrowedBytes::Mlua(b) => b,
            BorrowedBytes::Luaur(b) => b,
        }
    }
}
impl std::borrow::Borrow<[u8]> for BorrowedBytes {
    fn borrow(&self) -> &[u8] { self }
}
impl AsRef<[u8]> for BorrowedBytes {
    fn as_ref(&self) -> &[u8] { self }
}
impl std::hash::Hash for BorrowedBytes {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) { (**self).hash(state) }
}
impl fmt::Debug for BorrowedBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { (**self).fmt(f) }
}
impl<T: AsRef<[u8]>> PartialEq<T> for BorrowedBytes {
    fn eq(&self, other: &T) -> bool { &**self == other.as_ref() }
}
impl Eq for BorrowedBytes {}
impl<T: AsRef<[u8]>> PartialOrd<T> for BorrowedBytes {
    fn partial_cmp(&self, other: &T) -> Option<std::cmp::Ordering> { (**self).partial_cmp(other.as_ref()) }
}
impl Ord for BorrowedBytes {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering { (**self).cmp(&**other) }
}

//! `Table` handle and iterators unified across `mlua` and `luaur`.

use std::fmt;

use crate::{
    Error, FromLua, FromLuaMulti, Function, Integer, IntoLua, IntoLuaMulti, Lua, MultiValue, Result,
    Value, WeakLua,
};

#[derive(Clone)]
pub enum Table {
    Mlua(mlua_c::Table),
    Luaur(luaur_rt::Table),
}

impl fmt::Debug for Table {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Table({:p})", self.to_pointer())
    }
}

impl PartialEq for Table {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Table::Mlua(a), Table::Mlua(b)) => a == b,
            (Table::Luaur(a), Table::Luaur(b)) => a == b,
            _ => false,
        }
    }
}

impl Table {
    pub fn lua(&self) -> Lua {
        match self {
            Table::Mlua(t) => Lua::Mlua(t.weak_lua().upgrade()),
            Table::Luaur(t) => Lua::Luaur(t.lua()),
        }
    }

    pub fn weak_lua(&self) -> WeakLua {
        match self {
            Table::Mlua(t) => WeakLua::Mlua(t.weak_lua().clone()),
            Table::Luaur(t) => WeakLua::Luaur(t.lua().weak()),
        }
    }

    pub fn get<V: FromLua>(&self, key: impl IntoLua) -> Result<V> {
        let lua = self.lua();
        let k = key.into_lua(&lua)?;
        let v = match self {
            Table::Mlua(t) => Value::from_mlua(t.get::<mlua_c::Value>(k.into_mlua()?).map_err(Error::from)?),
            Table::Luaur(t) => Value::from_luaur(t.get::<luaur_rt::Value>(k.into_luaur()?).map_err(Error::from)?),
        };
        V::from_lua(v, &lua)
    }

    pub fn raw_get<V: FromLua>(&self, key: impl IntoLua) -> Result<V> {
        let lua = self.lua();
        let k = key.into_lua(&lua)?;
        let v = match self {
            Table::Mlua(t) => Value::from_mlua(t.raw_get::<mlua_c::Value>(k.into_mlua()?).map_err(Error::from)?),
            Table::Luaur(t) => Value::from_luaur(t.raw_get::<luaur_rt::Value>(k.into_luaur()?).map_err(Error::from)?),
        };
        V::from_lua(v, &lua)
    }

    pub fn set(&self, key: impl IntoLua, value: impl IntoLua) -> Result<()> {
        let lua = self.lua();
        let k = key.into_lua(&lua)?;
        let v = value.into_lua(&lua)?;
        match self {
            Table::Mlua(t) => t.set(k.into_mlua()?, v.into_mlua()?).map_err(Error::from),
            Table::Luaur(t) => t.set(k.into_luaur()?, v.into_luaur()?).map_err(Error::from),
        }
    }

    pub fn raw_set(&self, key: impl IntoLua, value: impl IntoLua) -> Result<()> {
        let lua = self.lua();
        let k = key.into_lua(&lua)?;
        let v = value.into_lua(&lua)?;
        match self {
            Table::Mlua(t) => t.raw_set(k.into_mlua()?, v.into_mlua()?).map_err(Error::from),
            Table::Luaur(t) => t.raw_set(k.into_luaur()?, v.into_luaur()?).map_err(Error::from),
        }
    }

    pub fn contains_key(&self, key: impl IntoLua) -> Result<bool> {
        let lua = self.lua();
        let k = key.into_lua(&lua)?;
        let v = match self {
            Table::Mlua(t) => Value::from_mlua(t.get::<mlua_c::Value>(k.into_mlua()?).map_err(Error::from)?),
            Table::Luaur(t) => Value::from_luaur(t.get::<luaur_rt::Value>(k.into_luaur()?).map_err(Error::from)?),
        };
        Ok(!v.is_nil())
    }

    pub fn raw_contains_key(&self, key: impl IntoLua) -> Result<bool> {
        let lua = self.lua();
        let k = key.into_lua(&lua)?;
        let v = match self {
            Table::Mlua(t) => Value::from_mlua(t.raw_get::<mlua_c::Value>(k.into_mlua()?).map_err(Error::from)?),
            Table::Luaur(t) => Value::from_luaur(t.raw_get::<luaur_rt::Value>(k.into_luaur()?).map_err(Error::from)?),
        };
        Ok(!v.is_nil())
    }

    pub fn raw_len(&self) -> usize {
        match self {
            Table::Mlua(t) => t.raw_len(),
            Table::Luaur(t) => t.raw_len(),
        }
    }

    pub fn len(&self) -> Result<Integer> {
        match self {
            Table::Mlua(t) => t.len().map(|n| n as Integer).map_err(Error::from),
            Table::Luaur(t) => t.len().map(|n| n as Integer).map_err(Error::from),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Table::Mlua(t) => t.is_empty(),
            Table::Luaur(t) => t.is_empty(),
        }
    }

    pub fn raw_push(&self, value: impl IntoLua) -> Result<()> {
        let lua = self.lua();
        let v = value.into_lua(&lua)?;
        match self {
            Table::Mlua(t) => t.raw_push(v.into_mlua()?).map_err(Error::from),
            Table::Luaur(t) => t.raw_push(v.into_luaur()?).map_err(Error::from),
        }
    }

    pub fn push(&self, value: impl IntoLua) -> Result<()> {
        let lua = self.lua();
        let v = value.into_lua(&lua)?;
        match self {
            Table::Mlua(t) => t.push(v.into_mlua()?).map_err(Error::from),
            Table::Luaur(t) => t.push(v.into_luaur()?).map_err(Error::from),
        }
    }

    pub fn raw_pop<V: FromLua>(&self) -> Result<V> {
        let lua = self.lua();
        let v = match self {
            Table::Mlua(t) => Value::from_mlua(t.raw_pop::<mlua_c::Value>().map_err(Error::from)?),
            Table::Luaur(t) => Value::from_luaur(t.raw_pop::<luaur_rt::Value>().map_err(Error::from)?),
        };
        V::from_lua(v, &lua)
    }

    pub fn pop<V: FromLua>(&self) -> Result<V> {
        let lua = self.lua();
        let v = match self {
            Table::Mlua(t) => Value::from_mlua(t.pop::<mlua_c::Value>().map_err(Error::from)?),
            Table::Luaur(t) => Value::from_luaur(t.pop::<luaur_rt::Value>().map_err(Error::from)?),
        };
        V::from_lua(v, &lua)
    }

    pub fn raw_insert(&self, idx: Integer, value: impl IntoLua) -> Result<()> {
        let lua = self.lua();
        let v = value.into_lua(&lua)?;
        match self {
            Table::Mlua(t) => t.raw_insert(idx as mlua_c::Integer, v.into_mlua()?).map_err(Error::from),
            Table::Luaur(t) => t.raw_insert(idx, v.into_luaur()?).map_err(Error::from),
        }
    }

    pub fn raw_remove(&self, key: impl IntoLua) -> Result<()> {
        let lua = self.lua();
        let k = key.into_lua(&lua)?;
        match self {
            Table::Mlua(t) => t.raw_remove(k.into_mlua()?).map_err(Error::from),
            Table::Luaur(t) => t.raw_set(k.into_luaur()?, luaur_rt::Value::Nil).map_err(Error::from),
        }
    }

    pub fn clear(&self) -> Result<()> {
        match self {
            Table::Mlua(t) => t.clear().map_err(Error::from),
            Table::Luaur(t) => t.clear().map_err(Error::from),
        }
    }

    pub fn pairs<K: FromLua, V: FromLua>(&self) -> TablePairs<'_, K, V> {
        match self {
            Table::Mlua(t) => TablePairs::Mlua {
                inner: t.pairs::<mlua_c::Value, mlua_c::Value>(),
                lua: self.lua(),
                _marker: std::marker::PhantomData,
            },
            Table::Luaur(t) => TablePairs::Luaur {
                inner: t.pairs::<luaur_rt::Value, luaur_rt::Value>(),
                lua: self.lua(),
                _marker: std::marker::PhantomData,
            },
        }
    }

    pub fn sequence_values<V: FromLua>(&self) -> TableSequence<'_, V> {
        match self {
            Table::Mlua(t) => TableSequence::Mlua {
                inner: t.sequence_values::<mlua_c::Value>(),
                lua: self.lua(),
                _marker: std::marker::PhantomData,
            },
            Table::Luaur(t) => TableSequence::Luaur {
                inner: t.sequence_values::<luaur_rt::Value>(),
                lua: self.lua(),
                _marker: std::marker::PhantomData,
            },
        }
    }

    pub fn for_each<K: FromLua, V: FromLua>(&self, mut f: impl FnMut(K, V) -> Result<()>) -> Result<()> {
        for pair in self.pairs::<K, V>() {
            let (k, v) = pair?;
            f(k, v)?;
        }
        Ok(())
    }

    pub fn for_each_value<V: FromLua>(&self, mut f: impl FnMut(V) -> Result<()>) -> Result<()> {
        for v in self.sequence_values::<V>() {
            f(v?)?;
        }
        Ok(())
    }

    pub fn metatable(&self) -> Option<Table> {
        match self {
            Table::Mlua(t) => t.metatable().map(Table::Mlua),
            Table::Luaur(t) => t.metatable().map(Table::Luaur),
        }
    }

    pub fn get_metatable(&self) -> Option<Table> {
        self.metatable()
    }

    /// Sets Luau's `safeenv` import-caching flag on this table (`()` in mlua 0.12).
    pub fn set_safeenv(&self, enabled: bool) {
        match self {
            Table::Mlua(t) => t.set_safeenv(enabled),
            Table::Luaur(t) => {
                let _g = self.lua().enter();
                let l = t.lua();
                unsafe {
                    let _ = l.exec_raw::<(), _>(t.clone(), |s| {
                        luaur_vm::functions::lua_setsafeenv::lua_setsafeenv(s, -1, enabled as i32);
                    });
                }
            }
        }
    }

    pub fn set_metatable(&self, metatable: Option<Table>) -> Result<()> {
        match self {
            Table::Mlua(t) => {
                let mt = match metatable {
                    Some(Table::Mlua(m)) => Some(m),
                    Some(_) => return Err(Error::runtime("metatable belongs to another VM")),
                    None => None,
                };
                t.set_metatable(mt).map_err(Error::from)
            }
            Table::Luaur(t) => {
                let mt = match metatable {
                    Some(Table::Luaur(m)) => Some(m),
                    Some(_) => return Err(Error::runtime("metatable belongs to another VM")),
                    None => None,
                };
                t.set_metatable(mt).map_err(Error::from)
            }
        }
    }

    pub fn is_readonly(&self) -> bool {
        match self {
            Table::Mlua(t) => t.is_readonly(),
            Table::Luaur(t) => t.is_readonly(),
        }
    }

    pub fn set_readonly(&self, enabled: bool) {
        match self {
            Table::Mlua(t) => t.set_readonly(enabled),
            Table::Luaur(t) => t.set_readonly(enabled),
        }
    }

    pub fn to_pointer(&self) -> *const std::ffi::c_void {
        match self {
            Table::Mlua(t) => t.to_pointer(),
            Table::Luaur(t) => t.to_pointer(),
        }
    }

    pub fn equals(&self, other: &Table) -> Result<bool> {
        match (self, other) {
            (Table::Mlua(a), Table::Mlua(b)) => a.equals(b).map_err(Error::from),
            (Table::Luaur(a), Table::Luaur(b)) => a.equals(b).map_err(Error::from),
            _ => Ok(false),
        }
    }

    pub fn call<R: FromLuaMulti>(&self, args: impl IntoLuaMulti) -> Result<R> {
        let lua = self.lua();
        let mv = args.into_lua_multi(&lua)?;
        let mut with_self = MultiValue::with_capacity(mv.len() + 1);
        with_self.push_back(Value::Table(self.clone()));
        with_self.extend(mv);
        let call_fn: Value = self
            .metatable()
            .ok_or_else(|| Error::runtime("attempt to call a table without a metatable"))?
            .raw_get("__call")?;
        Function::from_lua(call_fn, &lua)?.call(with_self)
    }

    pub fn call_method<R: FromLuaMulti>(&self, name: &str, args: impl IntoLuaMulti) -> Result<R> {
        let f: Function = self.get(name)?;
        let lua = self.lua();
        let mut mv = args.into_lua_multi(&lua)?;
        mv.push_front(Value::Table(self.clone()));
        f.call(mv)
    }

    pub fn call_function<R: FromLuaMulti>(&self, name: &str, args: impl IntoLuaMulti) -> Result<R> {
        let f: Function = self.get(name)?;
        f.call(args)
    }
}

pub enum TablePairs<'a, K, V> {
    Mlua {
        inner: mlua_c::table::TablePairs<'a, mlua_c::Value, mlua_c::Value>,
        lua: Lua,
        _marker: std::marker::PhantomData<(K, V)>,
    },
    Luaur {
        inner: luaur_rt::TablePairs<luaur_rt::Value, luaur_rt::Value>,
        lua: Lua,
        _marker: std::marker::PhantomData<(K, V)>,
    },
}

impl<K: FromLua, V: FromLua> Iterator for TablePairs<'_, K, V> {
    type Item = Result<(K, V)>;
    fn next(&mut self) -> Option<Self::Item> {
        let ((k, v), lua) = match self {
            TablePairs::Mlua { inner, lua, .. } => match inner.next()? {
                Ok((k, v)) => ((Value::from_mlua(k), Value::from_mlua(v)), &*lua),
                Err(e) => return Some(Err(Error::from(e))),
            },
            TablePairs::Luaur { inner, lua, .. } => match inner.next()? {
                Ok((k, v)) => ((Value::from_luaur(k), Value::from_luaur(v)), &*lua),
                Err(e) => return Some(Err(Error::from(e))),
            },
        };
        Some(K::from_lua(k, lua).and_then(|k| V::from_lua(v, lua).map(|v| (k, v))))
    }
}

pub enum TableSequence<'a, V> {
    Mlua {
        inner: mlua_c::table::TableSequence<'a, mlua_c::Value>,
        lua: Lua,
        _marker: std::marker::PhantomData<V>,
    },
    Luaur {
        inner: luaur_rt::TableSequence<luaur_rt::Value>,
        lua: Lua,
        _marker: std::marker::PhantomData<V>,
    },
}

impl<V: FromLua> Iterator for TableSequence<'_, V> {
    type Item = Result<V>;
    fn next(&mut self) -> Option<Self::Item> {
        let (v, lua) = match self {
            TableSequence::Mlua { inner, lua, .. } => match inner.next()? {
                Ok(v) => (Value::from_mlua(v), &*lua),
                Err(e) => return Some(Err(Error::from(e))),
            },
            TableSequence::Luaur { inner, lua, .. } => match inner.next()? {
                Ok(v) => (Value::from_luaur(v), &*lua),
                Err(e) => return Some(Err(Error::from(e))),
            },
        };
        Some(V::from_lua(v, lua))
    }
}

//! The wire's copier on Luau's C API (wire.rs's rules, without mlua's typed values per entry): a captured table is walked
//! with `lua_rawgeti` / `lua_next` in one protected call, and a rebuilt one is made presized with `lua_createtable` and
//! filled with raw sets. Only the values mlua must make (instances, datatypes, a Random, a TweenInfo, a DateTime, a User) cross
//! through it: a capture keeps their stack slots in a side table and converts them after; a rebuild makes them first and
//! pushes them from a sequence. The results are the typed copier's (tools/parity/probes/loopback/remote_values.luau and
//! remote_tables.luau, run by tests/parity.rs; loopback_tests).

use std::{ffi::{c_int, c_void}, rc::Rc};

use mlua::{ffi, prelude::*};

use super::wire::{Key, Wire};
use crate::{Engine, InstanceId, lua::bindable::{self, Refused, Tally}, value::Str};

/// A value whose capture mlua finishes (an object's slot in the side table)
const PENDING: u32 = u32::MAX;

/// Captures the tables among `values` (the rest as wire.rs captures them) into wire values, tables starting above the call's
/// frame of `height` values (wire.rs `capture_all`), the call's copy counted against ree's guard (bindable.rs [`Tally`])
pub fn capture_all(lua: &Lua, engine: &Engine, values: &[LuaValue], height: usize) -> Result<Box<[Wire]>, Refused> {
    capture_iter(lua, engine, values.iter(), height)
}

/// [`capture_all`] from borrowed values directly (no intermediate `Vec<LuaValue>` or `LuaValue` clones)
pub(super) fn capture_iter<'a>(lua: &Lua, engine: &Engine, values: impl ExactSizeIterator<Item = &'a LuaValue>, height: usize) -> Result<Box<[Wire]>, Refused> {
    let mut out = Vec::with_capacity(values.len());
    let mut tally = Tally::default();
    for value in values {
        tally.add(super::wire::bytes_of(value))?;
        out.push(match value {
            LuaValue::Table(table) => capture_table(lua, engine, table, height, &mut tally)?,
            other => super::wire::capture(lua, engine, other, &mut Vec::new(), height, &mut tally)?,
        });
    }
    Ok(out.into_boxed_slice())
}

/// What a raw walk found: the tree with objects left as `Wire::Pending`-like placeholders, and those objects' order
struct Walk<'a> {
    error: Option<String>,
    objects: u32,
    /// Stack index of the lazily created side table (0 = not yet created; -1 = inline mode, bail on non-instance userdata)
    side: c_int,
    /// What the call's copy has made so far
    tally: &'a mut Tally,
}

/// Captures a Luau table directly from an active C stack slot without `lua.exec_raw` or mlua
/// allocations. Returns `None` (with stack height unchanged) if the table contains non-instance
/// userdata, slow keys, or would raise an error (caller falls back to the general path).
pub(crate) unsafe fn try_capture_table_on_stack(state: *mut ffi::lua_State, index: c_int, height: usize, tally: &mut Tally) -> Option<Wire> {
    unsafe {
        let top_before = ffi::lua_gettop(state);
        let mut walk = Walk { error: None, objects: 0, side: -1, tally };
        let mut ancestors: Vec<*const c_void> = Vec::new();
        let res = walk_table(state, index, &mut ancestors, height, &mut walk);
        ffi::lua_settop(state, top_before);
        res.ok()
    }
}

fn capture_table(lua: &Lua, engine: &Engine, table: &LuaTable, height: usize, tally: &mut Tally) -> Result<Wire, Refused> {
    // (a walk that falls back to the typed copier counts its table again from here)
    let counted = (tally.values, tally.bytes);
    let mut walk = Walk { error: None, objects: 0, side: 0, tally };
    let mut tree: Option<Wire> = None;
    // (the side table: lazily allocated only if the walk actually meets a non-Instance userdata)
    let objects: LuaValue = unsafe {
        lua.exec_raw(table, |state| {
            // Reserve stack slot 2 for the lazy side table (nil until the first non-instance userdata).
            ffi::lua_pushnil(state);
            let mut ancestors: Vec<*const c_void> = Vec::new();
            match walk_table(state, 1, &mut ancestors, height, &mut walk) {
                Ok(wire) => tree = Some(wire),
                Err(message) => walk.error = Some(message),
            }
            if walk.side > 0 {
                ffi::lua_pushvalue(state, walk.side);
                ffi::lua_replace(state, 1);
            } else {
                ffi::lua_pushnil(state);
                ffi::lua_replace(state, 1);
            }
            ffi::lua_settop(state, 1);
        })
    }
    .map_err(|error| error.to_string())?;
    if let Some(message) = walk.error {
        if message == FALLBACK {
            (walk.tally.values, walk.tally.bytes) = counted;
            return super::wire::capture(lua, engine, &LuaValue::Table(table.clone()), &mut Vec::new(), height, walk.tally);
        }
        return Err(Refused::Message(message));
    }
    let mut tree = tree.unwrap_or(Wire::Nil);
    if walk.objects > 0
        && let LuaValue::Table(objects) = objects
    {
        let mut finished = Vec::with_capacity(walk.objects as usize);
        for index in 1..=walk.objects {
            let value: LuaValue = objects.raw_get(index).map_err(|error| error.to_string())?;
            // (an object, counted by the walk: no table)
            finished.push(super::wire::capture(lua, engine, &value, &mut Vec::new(), height, &mut Tally::default())?);
        }
        let mut next = finished.into_iter();
        fill_objects(&mut tree, &mut next);
    }
    Ok(tree)
}

/// Replaces the walk's placeholders (in the walk's order) with the objects mlua captured
fn fill_objects(wire: &mut Wire, objects: &mut std::vec::IntoIter<Wire>) {
    match wire {
        Wire::Instance(id) if id.index == PENDING && id.generation == PENDING => *wire = objects.next().unwrap_or(Wire::Nil),
        Wire::Table(entries) => {
            for (_, item) in Rc::get_mut(entries).expect("freshly walked table is unique").iter_mut() {
                fill_objects(item, objects);
            }
        }
        _ => {}
    }
}

const PLACEHOLDER: Wire = Wire::Instance(InstanceId { index: PENDING, generation: PENDING });

/// The stack slot a value of type `kind` held by a table at `height` sits at: a table's is checked (bindable.rs
/// `nested_height`) before it is walked, so one too deep is refused before a cycle through it is found
fn item_height(kind: c_int, height: usize, array: bool) -> Result<usize, String> {
    if kind == ffi::LUA_TTABLE { crate::lua::bindable::nested_height(height, array) } else { Ok(height) }
}

/// The table at stack slot `index`, which sits at `height` (wire.rs `capture`), as a wire table (wire.rs
/// `capture_entries`' rules)
unsafe fn walk_table(state: *mut ffi::lua_State, index: c_int, ancestors: &mut Vec<*const c_void>, height: usize, walk: &mut Walk) -> Result<Wire, String> {
    unsafe {
        let pointer = ffi::lua_topointer(state, index);
        if ancestors.contains(&pointer) {
            return Err("tables cannot be cyclic".into());
        }
        if ffi::lua_checkstack(state, 5) == 0 {
            return Err("Max lua stack size reached".into());
        }
        ancestors.push(pointer);
        let length = ffi::lua_objlen(state, index) as usize;
        if length > 0 {
            let top = ffi::lua_gettop(state) + 1;
            // Fast path for dense number arrays (8 bytes/entry, single tally check, zero Key/Wire tags).
            if walk.tally.values.saturating_add(length as u64) <= bindable::COPY_VALUES {
                let mut nums: Vec<f64> = Vec::with_capacity(length.min(bindable::PRESIZE_LIMIT));
                let mut split_at: Option<(usize, c_int)> = None;
                for item in 1..=length {
                    let kind = ffi::lua_rawgeti_(state, index, item as c_int);
                    if kind == ffi::LUA_TNUMBER {
                        let number = ffi::lua_tonumber(state, top);
                        ffi::lua_pop(state, 1);
                        nums.push(if number != 0.0 && number.is_finite() && number.abs() < f64::MIN_POSITIVE { 0.0 } else { number });
                    } else {
                        split_at = Some((item, kind));
                        break;
                    }
                }
                match split_at {
                    None => {
                        walk.tally.values += length as u64;
                        ancestors.pop();
                        return Ok(Wire::Numbers(Rc::from(nums)));
                    }
                    Some((first_other, first_kind)) => {
                        walk.tally.values += nums.len() as u64;
                        let mut entries: Vec<(Key, Wire)> = Vec::with_capacity(length.min(bindable::PRESIZE_LIMIT));
                        for (idx, n) in nums.into_iter().enumerate() {
                            entries.push((Key::Index((idx + 1) as u32), Wire::Number(n)));
                        }
                        // Process the element already pushed on the stack at `top`.
                        let wire = match walk.tally.add(stack_bytes(state, top, first_kind)).and_then(|()| item_height(first_kind, height, true)) {
                            Ok(inner) => walk_typed(state, top, first_kind, ancestors, inner, walk),
                            Err(message) => Err(message),
                        };
                        ffi::lua_settop(state, top - 1);
                        let wire = wire?;
                        if !matches!(wire, Wire::Nil) {
                            entries.push((Key::Index(first_other as u32), wire));
                        }
                        for item in (first_other + 1)..=length {
                            let kind = ffi::lua_rawgeti_(state, index, item as c_int);
                            let wire = match walk.tally.add(stack_bytes(state, top, kind)).and_then(|()| item_height(kind, height, true)) {
                                Ok(inner) => walk_typed(state, top, kind, ancestors, inner, walk),
                                Err(message) => Err(message),
                            };
                            ffi::lua_settop(state, top - 1);
                            let wire = wire?;
                            if !matches!(wire, Wire::Nil) {
                                entries.push((Key::Index(item as u32), wire));
                            }
                        }
                        ancestors.pop();
                        return Ok(Wire::Table(Rc::from(entries)));
                    }
                }
            }
            let mut entries: Vec<(Key, Wire)> = Vec::new();
            entries.reserve_exact(length.min(bindable::PRESIZE_LIMIT));
            // (each item at the slot above the table's walk; lua_rawgeti gives its type)
            for item in 1..=length {
                let kind = ffi::lua_rawgeti_(state, index, item as c_int);
                // (every slot, a hole too: walking it is the copy's work)
                let wire = match walk.tally.add(stack_bytes(state, top, kind)).and_then(|()| item_height(kind, height, true)) {
                    Ok(inner) => walk_typed(state, top, kind, ancestors, inner, walk),
                    Err(message) => Err(message),
                };
                ffi::lua_settop(state, top - 1);
                let wire = wire?;
                if !matches!(wire, Wire::Nil) {
                    entries.push((Key::Index(item as u32), wire));
                }
            }
            ancestors.pop();
            return Ok(Wire::Table(Rc::from(entries)));
        }
        let mut entries: Vec<(Key, Wire)> = Vec::new();
        // (only a number key can name the same text as another key: string keys are unique)
        let mut numbered = false;
        ffi::lua_pushnil(state);
        while ffi::lua_next(state, index) != 0 {
            let top = ffi::lua_gettop(state);
            numbered |= ffi::lua_type(state, top - 1) == ffi::LUA_TNUMBER;
            let key = match key_name(state, top - 1) {
                Some(key) => key,
                None => {
                    // (other keys are named as bindable.rs names them: through mlua, rare)
                    slow_key(state, top - 1)?
                }
            };
            let kind = ffi::lua_type(state, top);
            let wire = match walk.tally.add(key.len() + stack_bytes(state, top, kind)).and_then(|()| item_height(kind, height, false)) {
                Ok(inner) => walk_typed(state, top, kind, ancestors, inner, walk),
                Err(message) => Err(message),
            };
            ffi::lua_settop(state, top - 1);
            let wire = wire?;
            if !matches!(wire, Wire::Nil) {
                entries.push((Key::Name(key), wire));
            }
        }
        if numbered {
            keep_later(&mut entries);
        }
        ancestors.pop();
        Ok(Wire::Table(Rc::from(entries)))
    }
}

/// Of entries whose keys name the same text, the later one, in its own place (as wire.rs `capture_entries`
/// leaves them: a table's set keeps the later value)
fn keep_later(entries: &mut Vec<(Key, Wire)>) {
    let mut seen = rustc_hash::FxHashSet::default();
    let mut kept: Vec<(Key, Wire)> = Vec::with_capacity(entries.len());
    for (key, wire) in entries.drain(..).rev() {
        let name = match &key {
            Key::Name(name) => name.clone(),
            Key::Index(_) => {
                kept.push((key, wire));
                continue;
            }
        };
        if seen.insert(name) {
            kept.push((key, wire));
        }
    }
    kept.reverse();
    *entries = kept;
}

/// The bytes a copy of the string or buffer at stack slot `index` (of type `kind`) makes; 0 for other values
#[inline]
unsafe fn stack_bytes(state: *mut ffi::lua_State, index: c_int, kind: c_int) -> usize {
    if kind == ffi::LUA_TSTRING || kind == ffi::LUA_TBUFFER { unsafe { ffi::lua_objlen(state, index) as usize } } else { 0 }
}

/// A string or number key's text without mlua (a number truncated to a 64-bit integer, as bindable.rs `key_name`)
unsafe fn key_name(state: *mut ffi::lua_State, index: c_int) -> Option<Str> {
    unsafe {
        match ffi::lua_type(state, index) {
            ffi::LUA_TSTRING => {
                let mut length = 0usize;
                let text = ffi::lua_tolstring(state, index, &mut length) as *const u8;
                Some(Str::new(std::slice::from_raw_parts(text, length)))
            }
            ffi::LUA_TNUMBER => {
                let number = ffi::lua_tonumber(state, index);
                let integer = if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&number) { number as i64 } else { i64::MIN };
                Some(Str::from(integer.to_string()))
            }
            _ => None,
        }
    }
}

/// What a key other than a string or a number gives: a boolean's or thread's error, else [`FALLBACK`] (its text is named
/// through mlua, as bindable.rs names it: the typed copier takes the whole value)
unsafe fn slow_key(state: *mut ffi::lua_State, index: c_int) -> Result<Str, String> {
    unsafe {
        match ffi::lua_type(state, index) {
            ffi::LUA_TBOOLEAN | ffi::LUA_TTHREAD => Err("Invalid table key type used".into()),
            _ => Err(FALLBACK.into()),
        }
    }
}

/// The walk met a key the typed copier names
const FALLBACK: &str = "\u{0}fallback";

/// The value at stack slot `index`, whose type is `kind` (wire.rs `capture`'s rules): an object other than an instance goes
/// to the side table; a table sits at `height`
#[inline]
unsafe fn walk_typed(state: *mut ffi::lua_State, index: c_int, kind: c_int, ancestors: &mut Vec<*const c_void>, height: usize, walk: &mut Walk) -> Result<Wire, String> {
    unsafe {
        Ok(match kind {
            ffi::LUA_TNIL => Wire::Nil,
            ffi::LUA_TBOOLEAN => Wire::Bool(ffi::lua_toboolean(state, index) != 0),
            ffi::LUA_TNUMBER => {
                let number = ffi::lua_tonumber(state, index);
                Wire::Number(if number != 0.0 && number.is_finite() && number.abs() < f64::MIN_POSITIVE { 0.0 } else { number })
            }
            ffi::LUA_TSTRING => {
                let mut length = 0usize;
                let text = ffi::lua_tolstring(state, index, &mut length) as *const u8;
                Wire::String(Str::new(std::slice::from_raw_parts(text, length)))
            }
            ffi::LUA_TVECTOR => {
                let vector = ffi::lua_tovector(state, index);
                Wire::Vector([*vector, *vector.add(1), *vector.add(2)])
            }
            ffi::LUA_TBUFFER => {
                let mut length = 0usize;
                let data = ffi::lua_tobuffer(state, index, &mut length) as *const u8;
                Wire::Buffer(Rc::from(std::slice::from_raw_parts(data, length)))
            }
            ffi::LUA_TTABLE => walk_table(state, index, ancestors, height, walk)?,
            ffi::LUA_TUSERDATA => match super::super::lua::raw::stack_instance(state, index) {
                Some(id) => Wire::Instance(id),
                None => {
                    if walk.side < 0 {
                        // Inline mode: bail out to general path for non-instance userdata
                        return Err(FALLBACK.into());
                    }
                    if walk.side == 0 {
                        // Lazily create side table in reserved slot 2 without shifting any stack indices.
                        ffi::lua_createtable(state, 4, 0);
                        ffi::lua_replace(state, 2);
                        walk.side = 2;
                    }
                    walk.objects += 1;
                    ffi::lua_pushvalue(state, index);
                    ffi::lua_rawseti(state, walk.side, walk.objects as _);
                    PLACEHOLDER
                }
            },
            // functions, threads, light userdata: nil
            _ => Wire::Nil,
        })
    }
}

/// A wire table rebuilt in the receiver's VM, instances mapped by `map`: the objects made by mlua first, then the table
/// with raw sets
pub fn rebuild_table(lua: &Lua, engine: &Engine, wire: &Wire, map: &dyn Fn(InstanceId) -> Option<InstanceId>) -> LuaResult<LuaValue> {
    if let Wire::Numbers(nums) = wire {
        return unsafe {
            lua.exec_raw((), |state| {
                ffi::lua_createtable(state, nums.len() as c_int, 0);
                for (i, &n) in nums.iter().enumerate() {
                    ffi::lua_pushnumber(state, n);
                    ffi::lua_rawseti_(state, -2, (i + 1) as c_int);
                }
            })
        };
    }
    let mut objects: Vec<LuaValue> = Vec::new();
    collect_objects(lua, engine, wire, map, &mut objects)?;
    let side = if objects.is_empty() { LuaValue::Nil } else { LuaValue::Table(lua.create_sequence_from(objects)?) };
    unsafe {
        lua.exec_raw(side, |state| {
            let mut next = 1;
            push_wire(state, wire, &mut next);
            ffi::lua_replace(state, 1);
            ffi::lua_settop(state, 1);
        })
    }
}

/// The values of a wire tree mlua makes (in [`push_wire`]'s order)
fn collect_objects(lua: &Lua, engine: &Engine, wire: &Wire, map: &dyn Fn(InstanceId) -> Option<InstanceId>, out: &mut Vec<LuaValue>) -> LuaResult<()> {
    match wire {
        Wire::Table(entries) => {
            for (_, item) in entries.iter() {
                collect_objects(lua, engine, item, map, out)?;
            }
        }
        Wire::Instance(id) => out.push(match map(*id) {
            Some(mapped) if engine.state.borrow().dom.get(mapped).is_some() => crate::lua::instance_value(lua, engine, mapped)?,
            _ => LuaValue::Boolean(false),
        }),
        Wire::Value(_) | Wire::Random(_) | Wire::TweenInfo { .. } | Wire::DateTime(_) | Wire::User(_) | Wire::Handle(_) | Wire::ColorKeypoint(_) | Wire::NumberKeypoint(_) | Wire::Proxy { .. } => {
            out.push(super::wire::rebuilt(lua, engine, wire, map)?)
        }
        _ => {}
    }
    Ok(())
}

/// Pushes a wire value; `next` is the next object's slot in the side table at stack slot 1. An instance the receiver lacks
/// was made `false`: it pushes nil
unsafe fn push_wire(state: *mut ffi::lua_State, wire: &Wire, next: &mut i64) {
    unsafe {
        match wire {
            Wire::Nil => ffi::lua_pushnil(state),
            Wire::Bool(flag) => ffi::lua_pushboolean(state, *flag as c_int),
            Wire::Number(number) => ffi::lua_pushnumber(state, *number),
            Wire::Vector([x, y, z]) => ffi::lua_pushvector(state, *x, *y, *z),
            Wire::String(text) => {
                ffi::lua_pushlstring(state, text.as_bytes().as_ptr() as *const _, text.len());
            }
            Wire::Buffer(bytes) => {
                let data = ffi::lua_newbuffer(state, bytes.len()) as *mut u8;
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
            }
            Wire::Numbers(nums) => {
                ffi::lua_checkstack(state, 3);
                ffi::lua_createtable(state, nums.len() as c_int, 0);
                for (i, &n) in nums.iter().enumerate() {
                    ffi::lua_pushnumber(state, n);
                    ffi::lua_rawseti_(state, -2, (i + 1) as c_int);
                }
            }
            Wire::Table(entries) => {
                let indexed = entries.iter().filter(|(key, _)| matches!(key, Key::Index(_))).count();
                // (room for the table, a key and a value: each nested table checks its own)
                ffi::lua_checkstack(state, 4);
                ffi::lua_createtable(state, indexed as c_int, (entries.len() - indexed) as c_int);
                let table = ffi::lua_gettop(state);
                for (key, item) in entries.iter() {
                    push_wire(state, item, next);
                    if ffi::lua_type(state, -1) == ffi::LUA_TNIL {
                        ffi::lua_pop(state, 1);
                        continue;
                    }
                    match key {
                        Key::Index(index) => ffi::lua_rawseti_(state, table, *index as c_int),
                        Key::Name(name) => {
                            ffi::lua_pushlstring(state, name.as_bytes().as_ptr() as *const _, name.len());
                            ffi::lua_insert(state, -2);
                            ffi::lua_rawset(state, table);
                        }
                    }
                }
            }
            Wire::Instance(_)
            | Wire::Value(_)
            | Wire::Random(_)
            | Wire::TweenInfo { .. }
            | Wire::DateTime(_)
            | Wire::User(_)
            | Wire::Handle(_)
            | Wire::ColorKeypoint(_)
            | Wire::NumberKeypoint(_)
            | Wire::Proxy { .. } => {
                ffi::lua_rawgeti(state, 1, *next as _);
                *next += 1;
                if matches!(wire, Wire::Instance(_)) && ffi::lua_type(state, -1) == ffi::LUA_TBOOLEAN {
                    ffi::lua_pop(state, 1);
                    ffi::lua_pushnil(state);
                }
            }
        }
    }
}

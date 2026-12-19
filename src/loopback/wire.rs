//! What a remote call's arguments (and a RemoteFunction's results) are while they cross from one VM to the other: plain
//! Rust values, captured at the call (a change the sender makes afterwards does not arrive) and rebuilt in the receiver's
//! VM, a table and a buffer anew for each handler. Measured in a playing session's two sides, each way alike (Studio
//! 0.747, tools/parity/probes/loopback/remote_values.luau, remote_tables.luau, remote_depth.luau, remote_nesting.luau):
//!
//! - The count of arguments, trailing nils included, arrives. Numbers arrive as they are, NaN, infinities and -0 too, but a
//!   subnormal double arrives as 0; strings and buffers byte for byte; a vector as a Vector3 (floats).
//! - A function, a thread, a newproxy userdata, an Enum, a RaycastParams and a SharedTable arrive as nil (a SharedTable alike over
//!   every remote, each way, at any size and without a warning: Studio 0.748, a play session's server and client, two runs; in a
//!   table it leaves a hole in an array, its dictionary entry is dropped, and as a key it is named `<SharedTable> (SharedTable:
//!   0x...)`), and so do an RBXScriptSignal, an OverlapParams, a CatalogSearchParams, a DockWidgetPluginGuiInfo, a
//!   Path2DControlPoint and the curve keys (FloatCurveKey, RotationCurveKey, ValueCurveKey: Studio 0.747,
//!   tools/parity/probes/loopback/remote_keys.luau). Color3, UDim, UDim2, Vector2, BrickColor, NumberRange,
//!   NumberSequence, ColorSequence, Rect, Ray, Font, DateTime, PhysicalProperties, Random, TweenInfo and EnumItems arrive
//!   equal, a CFrame with its rotation as the network carries it (an orientation id or a 15-bit quaternion:
//!   project::received::replicated; tools/parity/probes/loopback/cframe_wire.luau), and Region3, Region3int16, Vector2int16, Vector3int16, Content, ColorSequenceKeypoint, NumberSequenceKeypoint, Axes,
//!   Faces, PathWaypoint and SecurityCapabilities with the same text (remote_keys.luau, alone and in a table); the last four
//!   are the prelude's proxies, sent as their fields ([`Wire::Proxy`]). A User arrives as a User of the same text and user id
//!   (lua/users.rs; user_remotes.luau).
//! - An Instance arrives as the receiver's own when it has it (mapped at delivery, after the batch's earlier creations), else
//!   as nil: a server-only instance, a parentless one, a client-made one. An InstanceHandle arrives as a new handle of the
//!   receiver's own, else as a handle of none, as one of none does: over a RemoteEvent, an UnreliableRemoteEvent and a
//!   RemoteFunction's arguments and results, each way, alone and in a table; as a dictionary's key it is named
//!   `<InstanceRef> (Name)` (Studio 0.748, tools/parity/probes/loopback/remote_instance_handles.luau, three captures alike).
//! - Tables as BindableEvent copies them (lua/bindable.rs: the border decides array or dictionary, a dictionary's keys
//!   become strings, `Invalid table key type used`, `tables cannot be cyclic`), except that a function or an instance the
//!   receiver lacks leaves a hole in an array, a function's dictionary entry is dropped, and a table nested too deep for
//!   the Lua stack is refused at the sender with `Max lua stack size reached`, counted as BindableEvent:Fire counts it
//!   (bindable.rs `nested_height`) from the call's frame: `self` and the arguments (the player among them for FireClient
//!   and InvokeClient), a callback's results alone. So FireServer and FireAllClients take an array nested 299 deep and a
//!   dictionary 150 deep, FireClient 298 and 149, one level less for each further argument, and a RemoteFunction's
//!   callback may return an array 300 deep (three captures alike).

use std::rc::Rc;

use lune_roblox::datatypes::types as lune;
use mlua::prelude::*;
use rbx_dom_weak::types::{self as dom, Variant};

use crate::{Engine, InstanceId, lua::bindable::{self, Refused, Tally}, value::{Str, Value}};

/// A sent value.
#[derive(Clone, Debug)]
pub enum Wire {
    Nil,
    Bool(bool),
    Number(f64),
    Vector([f32; 3]),
    String(Str),
    Buffer(Rc<[u8]>),
    /// The sender's instance: the receiver's copy of it, or nil
    Instance(InstanceId),
    /// An InstanceHandle of the sender's instance, or of none: a handle of the receiver's copy, or of none
    Handle(Option<InstanceId>),
    /// A datatype or EnumItem (never `Value::Lua`)
    Value(Value),
    Random(crate::lua::types::RandomState),
    TweenInfo { time: f64, style: crate::reflection::EnumItemId, direction: crate::reflection::EnumItemId, repeats: f64, reverses: bool, delay: f64 },
    DateTime(f64),
    User(crate::lua::users::LUser),
    ColorKeypoint(lune::ColorSequenceKeypoint),
    NumberKeypoint(lune::NumberSequenceKeypoint),
    /// A prelude proxy datatype (Faces, Axes, PathWaypoint, SecurityCapabilities) as its typeof and fields, which the receiver's
    /// prelude makes it again from (lua/prelude.luau `ProxyFields`, `ProxyFromFields`)
    Proxy { kind: Box<str>, fields: Box<[Wire]> },
    /// A dense 1..=N array of numbers (8 bytes/element instead of 64 bytes/element for `Table`)
    Numbers(Rc<[f64]>),
    Table(Rc<[(Key, Wire)]>),
}

#[derive(Clone, Debug)]
pub enum Key {
    Index(u32),
    Name(Str),
}

/// The arguments of a call, captured, their tables starting above the call's frame of `height` values (the module's notes): an
/// error's text when one cannot be sent.
pub fn capture_all(lua: &Lua, engine: &Engine, values: &[LuaValue], height: usize) -> Result<Box<[Wire]>, Refused> {
    // (tables through the C API's copier: copier.rs)
    super::copier::capture_all(lua, engine, values, height)
}

/// [`capture_all`] from borrowed values directly (no intermediate `Vec<LuaValue>` or `LuaValue` clones)
pub(super) fn capture_iter<'a>(lua: &Lua, engine: &Engine, values: impl ExactSizeIterator<Item = &'a LuaValue>, height: usize) -> Result<Box<[Wire]>, Refused> {
    super::copier::capture_iter(lua, engine, values, height)
}

/// A received table each handler rebuilds (copier.rs), its instances already the receiver's
pub struct Delivered(pub Rc<Wire>);

impl LuaUserData for Delivered {}

/// Whether `entries` contains any `Instance` or `Handle` that must be mapped per receiver
fn has_instances(entries: &[(Key, Wire)]) -> bool {
    entries.iter().any(|(_, item)| match item {
        Wire::Instance(_) | Wire::Handle(_) => true,
        Wire::Table(inner) => has_instances(inner),
        _ => false,
    })
}

/// `wire`'s instances made the receiver's (`map`): in a table, an instance it lacks nil; a handle's, one it lacks none
fn map_instances(wire: &mut Wire, map: &dyn Fn(InstanceId) -> Option<InstanceId>) {
    match wire {
        Wire::Handle(target) => *target = target.and_then(map),
        Wire::Table(entries) => {
            if !has_instances(entries) {
                return;
            }
            if let Some(entries) = Rc::get_mut(entries) {
                for (_, item) in entries.iter_mut() {
                    match item {
                        Wire::Instance(id) => *item = map(*id).map_or(Wire::Nil, Wire::Instance),
                        Wire::Table(_) | Wire::Handle(_) => map_instances(item, map),
                        _ => {}
                    }
                }
                return;
            }
            let mapped: Vec<(Key, Wire)> = entries
                .iter()
                .map(|(key, item)| {
                    let mut item = item.clone();
                    match &mut item {
                        Wire::Instance(id) => item = map(*id).map_or(Wire::Nil, Wire::Instance),
                        Wire::Table(_) | Wire::Handle(_) => map_instances(&mut item, map),
                        _ => {}
                    }
                    (key.clone(), item)
                })
                .collect();
            *entries = Rc::from(mapped);
        }
        _ => {}
    }
}

/// The bytes a copy of `value` makes: a string's or a buffer's (bindable.rs [`Tally`])
#[inline]
pub fn bytes_of(value: &LuaValue) -> usize {
    match value {
        LuaValue::String(text) => text.as_bytes().len(),
        LuaValue::Buffer(buffer) => buffer.len(),
        _ => 0,
    }
}

/// A value as it is sent. `ancestors`: the tables it is inside of; `height`: the stack slot a table sits at (bindable.rs
/// `nested_height`); `tally`: what the call's copy has made so far, each of a table's entries counted as it is walked.
pub fn capture(lua: &Lua, engine: &Engine, value: &LuaValue, ancestors: &mut Vec<*const std::ffi::c_void>, height: usize, tally: &mut Tally) -> Result<Wire, Refused> {
    Ok(match value {
        LuaValue::Nil => Wire::Nil,
        LuaValue::Boolean(flag) => Wire::Bool(*flag),
        LuaValue::Integer(number) => Wire::Number(*number as f64),
        LuaValue::Number(number) => Wire::Number(number_sent(*number)),
        LuaValue::String(text) => Wire::String(Str::new(&text.as_bytes())),
        LuaValue::Buffer(buffer) => Wire::Buffer(Rc::from(buffer.to_vec())),
        LuaValue::Vector(vector) => Wire::Vector([vector.x(), vector.y(), vector.z()]),
        LuaValue::Table(table) => capture_table(lua, engine, table, ancestors, height, tally)?,
        LuaValue::UserData(userdata) => match capture_userdata(userdata) {
            Wire::Nil => capture_proxy(lua, engine, userdata)?,
            wire => wire,
        },
        // functions, threads, light userdata, errors: nil
        _ => Wire::Nil,
    })
}

/// A prelude proxy datatype as its typeof and fields (lua/prelude.luau `ProxyFields`); nil for any other userdata
fn capture_proxy(lua: &Lua, engine: &Engine, userdata: &LuaAnyUserData) -> Result<Wire, Refused> {
    let failed = |error: LuaError| Refused::Message(error.to_string());
    let fields: LuaFunction = engine.prelude().exports.get("ProxyFields").map_err(failed)?;
    let (kind, list) = crate::lua::shared_table::engine_work(engine, || fields.call::<(Option<String>, Option<LuaTable>)>(userdata.clone())).map_err(failed)?;
    let (Some(kind), Some(list)) = (kind, list) else { return Ok(Wire::Nil) };
    let mut captured = Vec::new();
    for field in list.sequence_values::<LuaValue>() {
        captured.push(capture(lua, engine, &field.map_err(failed)?, &mut Vec::new(), 0, &mut Tally::default())?);
    }
    Ok(Wire::Proxy { kind: kind.into(), fields: captured.into_boxed_slice() })
}

/// A number as it arrives: a subnormal one as 0 (measured), the rest as they are
#[inline]
fn number_sent(number: f64) -> f64 {
    if number != 0.0 && number.is_finite() && number.abs() < f64::MIN_POSITIVE { 0.0 } else { number }
}

/// A stored property value as it reaches the other VM: a datatype a script made (kept by the engine as its VM's userdata: a
/// part's CustomPhysicalProperties, say) as an engine value, a CFrame's rotation as the network carries it ([`carried`]); a
/// table, function or other VM value as None
#[inline]
pub fn portable(value: &Value) -> Option<Value> {
    held(value).map(|value| carried(value, false))
}

/// Property `name` of an instance of `class` as the other side's copy stores it: [`portable`], then a CFrame stored as that
/// side stores one a script writes (lua/instance.rs stored_cframe: a client orthonormalizes an Attachment's received CFrame,
/// as measured: tools/parity/probes/loopback/cframe_wire.luau)
#[inline]
pub fn portable_property(reflection: &crate::reflection::Reflection, class: crate::reflection::ClassId, name: crate::NameId, value: &Value) -> Option<Value> {
    let value = portable(value)?;
    if let Value::Dom(variant) = &value
        && let Variant::CFrame(cframe) = &**variant
        && let Some(stored) = crate::lua::instance::stored_cframe(reflection, class, name, cframe)
    {
        return Some(Value::Dom(Rc::new(Variant::CFrame(stored))));
    }
    Some(value)
}

/// An attribute's value as it reaches the other VM: as [`portable`], but a CFrame keeps its rotation unless its columns are
/// three different axes (project::received::attribute_replicated)
#[inline]
pub fn portable_attribute(value: &Value) -> Option<Value> {
    held(value).map(|value| carried(value, true))
}

/// A CFrame as the network carries it (project::received::replicated_cframe); any other value as it is
#[inline]
fn carried(value: Value, attribute: bool) -> Value {
    if let Value::Dom(variant) = &value
        && let Variant::CFrame(cframe) = &**variant
    {
        return Value::Dom(Rc::new(Variant::CFrame(crate::project::received::replicated_cframe(cframe, attribute))));
    }
    value
}

/// A stored value the other VM can hold (a VM's own datatype userdata as an engine value)
#[inline]
fn held(value: &Value) -> Option<Value> {
    match value {
        Value::Lua(lua_value) => match &**lua_value {
            LuaValue::UserData(userdata) => match capture_userdata(userdata) {
                Wire::Value(value) => Some(value),
                _ => None,
            },
            LuaValue::Vector(vector) => Some(Value::Vector3(dom::Vector3::new(vector.x(), vector.y(), vector.z()))),
            _ => None,
        },
        other => Some(other.clone()),
    }
}

fn capture_userdata(userdata: &LuaAnyUserData) -> Wire {
    use crate::lua::types::{LDateTime, LRandom, LTweenInfo};
    if let Some(id) = crate::lua::raw::instance_of_ud(userdata) {
        return Wire::Instance(id);
    }
    if let Some(target) = crate::lua::types::instance_handle_of(&LuaValue::UserData(userdata.clone())) {
        return Wire::Handle(target);
    }
    if let Ok(random) = userdata.borrow::<LRandom>() {
        return Wire::Random(random.0.get());
    }
    if let Ok(info) = userdata.borrow::<LTweenInfo>() {
        return Wire::TweenInfo { time: info.time(), style: info.easing_style, direction: info.easing_direction, repeats: info.repeats(), reverses: info.reverses, delay: info.delay() };
    }
    if let Ok(time) = userdata.borrow::<LDateTime>() {
        return Wire::DateTime(time.0);
    }
    if let Ok(user) = userdata.borrow::<crate::lua::users::LUser>() {
        return Wire::User(*user);
    }
    if let Ok(keypoint) = userdata.borrow::<lune::ColorSequenceKeypoint>() {
        return Wire::ColorKeypoint(*keypoint);
    }
    if let Ok(keypoint) = userdata.borrow::<lune::NumberSequenceKeypoint>() {
        return Wire::NumberKeypoint(*keypoint);
    }
    let dom = |variant: Variant| Wire::Value(Value::Dom(Rc::new(variant)));
    if let Ok(v) = userdata.borrow::<lune::Ray>() {
        return dom(Variant::Ray(dom::Ray::from(*v)));
    }
    if let Ok(v) = userdata.borrow::<lune::PhysicalProperties>() {
        return dom(Variant::PhysicalProperties(dom::PhysicalProperties::Custom(dom::CustomPhysicalProperties::from(*v))));
    }
    if let Ok(v) = userdata.borrow::<lune::Faces>() {
        return dom(Variant::Faces(dom::Faces::from(*v)));
    }
    if let Ok(v) = userdata.borrow::<lune::Axes>() {
        return dom(Variant::Axes(dom::Axes::from(*v)));
    }
    if let Ok(v) = userdata.borrow::<lune::Region3>() {
        return dom(Variant::Region3(dom::Region3::from(*v)));
    }
    if let Ok(v) = userdata.borrow::<lune::Region3int16>() {
        return dom(Variant::Region3int16(dom::Region3int16::from(*v)));
    }
    if let Ok(v) = userdata.borrow::<lune::Vector2int16>() {
        return dom(Variant::Vector2int16(dom::Vector2int16::from(*v)));
    }
    if let Ok(v) = userdata.borrow::<lune::Vector3int16>() {
        return dom(Variant::Vector3int16(dom::Vector3int16::from(*v)));
    }
    match crate::lua::convert::from_lua(&LuaValue::UserData(userdata.clone())) {
        // (EnumItems, Font, Content and the datatypes the engine stores: VM-independent values; a CFrame as it crosses)
        Value::Lua(_) | Value::Instance(_) => Wire::Nil,
        value => Wire::Value(carried(value, false)),
    }
}

fn capture_table(lua: &Lua, engine: &Engine, table: &LuaTable, ancestors: &mut Vec<*const std::ffi::c_void>, height: usize, tally: &mut Tally) -> Result<Wire, Refused> {
    let pointer = table.to_pointer();
    if ancestors.contains(&pointer) {
        return Err(Refused::Message("tables cannot be cyclic".into()));
    }
    ancestors.push(pointer);
    let entries = capture_entries(lua, engine, table, ancestors, height, tally);
    ancestors.pop();
    Ok(Wire::Table(Rc::from(entries?)))
}

/// The stack slot a value held by a table at `height` sits at: a table's is checked (bindable.rs `nested_height`) before
/// it is walked, so one too deep is refused before a cycle through it is found
fn item_height(item: &LuaValue, height: usize, array: bool) -> Result<usize, String> {
    if matches!(item, LuaValue::Table(_)) { bindable::nested_height(height, array) } else { Ok(height) }
}

fn capture_entries(lua: &Lua, engine: &Engine, table: &LuaTable, ancestors: &mut Vec<*const std::ffi::c_void>, height: usize, tally: &mut Tally) -> Result<Vec<(Key, Wire)>, Refused> {
    let length = table.raw_len();
    if length > 0 {
        // an array: indices 1 to the border, a value that does not arrive leaving a hole
        let mut entries = Vec::with_capacity(length.min(bindable::PRESIZE_LIMIT));
        for index in 1..=length {
            let item: LuaValue = table.raw_get(index).map_err(|error| error.to_string())?;
            // (every slot, a hole too: walking it is the copy's work)
            tally.add(bytes_of(&item))?;
            let wire = capture(lua, engine, &item, ancestors, item_height(&item, height, true)?, tally)?;
            if !matches!(wire, Wire::Nil) {
                entries.push((Key::Index(index as u32), wire));
            }
        }
        return Ok(entries);
    }
    let mut entries = Vec::new();
    for pair in table.pairs::<LuaValue, LuaValue>() {
        let (key, item) = pair.map_err(|error| error.to_string())?;
        let key = bindable::key_name(lua, engine, table, &key)?;
        tally.add(key.len() + bytes_of(&item))?;
        let wire = capture(lua, engine, &item, ancestors, item_height(&item, height, false)?, tally)?;
        if !matches!(wire, Wire::Nil) {
            entries.push((Key::Name(Str::new(&key)), wire));
        }
    }
    keep_last_of_each_name(&mut entries);
    Ok(entries)
}

/// Of the entries whose names are equal, the last, where it is among the others: keys that end up equal keep the later
/// one, as a table's set does (two keys of a table are equal once they are names: a number and its text).
///
/// The names are compared once the table is walked, by sorting their places: looking each new key up among all the
/// entries before it, a table of 10,000 keys made 50 million comparisons.
fn keep_last_of_each_name(entries: &mut Vec<(Key, Wire)>) {
    fn name(entry: &(Key, Wire)) -> &[u8] {
        match &entry.0 {
            Key::Name(name) => name.as_bytes(),
            Key::Index(_) => &[],
        }
    }
    let count = entries.len();
    if count < 2 {
        return;
    }
    let mut gone: Vec<bool> = Vec::new();
    if count <= 16 {
        for earlier in 0..count - 1 {
            if entries[earlier + 1..].iter().any(|later| name(later) == name(&entries[earlier])) {
                gone.resize(count, false);
                gone[earlier] = true;
            }
        }
    } else {
        let mut order: Vec<u32> = (0..count as u32).collect();
        order.sort_unstable_by(|&a, &b| name(&entries[a as usize]).cmp(name(&entries[b as usize])).then(a.cmp(&b)));
        for pair in order.windows(2) {
            if name(&entries[pair[0] as usize]) == name(&entries[pair[1] as usize]) {
                gone.resize(count, false);
                gone[pair[0] as usize] = true;
            }
        }
    }
    if !gone.is_empty() {
        let mut place = 0;
        entries.retain(|_| {
            place += 1;
            !gone[place - 1]
        });
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    /// The entries left are those the walk left when it took each earlier entry of a name out as a later one came:
    /// the same entries in the same order, for tables short and long, with names repeated twice and many times.
    #[test]
    fn equal_names_keep_the_later_entry_where_it_is() {
        let mut seed = 0x5eed_0007u64;
        let mut next = move |limit: u64| {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            seed.wrapping_mul(0x2545_f491_4f6c_dd1d) % limit
        };
        let numbered = |entries: &[(Key, Wire)]| -> Vec<(Vec<u8>, u64)> {
            entries
                .iter()
                .map(|(key, wire)| match (key, wire) {
                    (Key::Name(name), Wire::Number(number)) => (name.as_bytes().to_vec(), *number as u64),
                    _ => unreachable!(),
                })
                .collect()
        };
        for round in 0..600 {
            let count = [0, 1, 2, 5, 16, 17, 40, 300][round % 8] + next(4) as usize;
            let names = 1 + next(if round % 3 == 0 { 4 } else { 2 * count as u64 + 1 });
            let keys: Vec<Vec<u8>> = (0..count).map(|_| format!("k{}", next(names)).into_bytes()).collect();
            let mut walked: Vec<(Key, Wire)> = Vec::new();
            let mut entries: Vec<(Key, Wire)> = Vec::new();
            for (number, key) in keys.iter().enumerate() {
                walked.retain(|(existing, _)| !matches!(existing, Key::Name(name) if name.as_bytes() == key.as_slice()));
                walked.push((Key::Name(Str::new(key)), Wire::Number(number as f64)));
                entries.push((Key::Name(Str::new(key)), Wire::Number(number as f64)));
            }
            keep_last_of_each_name(&mut entries);
            assert_eq!(numbered(&entries), numbered(&walked), "round {round}: {count} keys of {names} names");
        }
        // 10,000 keys, each name twice: in milliseconds
        let mut entries: Vec<(Key, Wire)> = (0..10_000).map(|number| (Key::Name(Str::from(format!("key{}", number % 5000))), Wire::Number(number as f64))).collect();
        let started = std::time::Instant::now();
        keep_last_of_each_name(&mut entries);
        let took = started.elapsed();
        eprintln!("wire: 10000 dictionary keys, 5000 names: {took:?}");
        assert_eq!(numbered(&entries).iter().map(|(_, number)| *number).collect::<Vec<_>>(), (5000..10_000).collect::<Vec<_>>());
        assert!(took < std::time::Duration::from_millis(500), "{took:?}");
    }
}

/// A value for the receiver's handlers: a table or buffer as a copy each handler rebuilds ([`Delivered`], copier.rs),
/// an instance as the receiver's own (`map`: the sender's id to the receiver's) or nil.
pub fn delivered(lua: &Lua, engine: &Engine, wire: Wire, map: &dyn Fn(InstanceId) -> Option<InstanceId>) -> LuaResult<Value> {
    Ok(match wire {
        Wire::Nil => Value::Nil,
        Wire::Bool(flag) => Value::Bool(flag),
        Wire::Number(number) => Value::Number(number),
        Wire::Vector([x, y, z]) => Value::Vector3(dom::Vector3::new(x, y, z)),
        Wire::String(text) => Value::String(text),
        Wire::Instance(id) => map(id).map_or(Value::Nil, Value::Instance),
        Wire::Value(value) => value,
        // (the message's own copy, kept: each handler rebuilds its table or buffer, or makes its handle, from it, copier.rs)
        mut kept @ (Wire::Table(_) | Wire::Numbers(_) | Wire::Buffer(_) | Wire::Handle(_)) => {
            map_instances(&mut kept, map);
            Value::Lua(Box::new(LuaValue::UserData(lua.create_userdata(Delivered(Rc::new(kept)))?)))
        }
        wire @ (Wire::Random(_) | Wire::TweenInfo { .. } | Wire::DateTime(_) | Wire::User(_) | Wire::ColorKeypoint(_) | Wire::NumberKeypoint(_) | Wire::Proxy { .. }) => {
            Value::Lua(Box::new(object(lua, engine, &wire)?))
        }
    })
}

/// [`delivered`] from a shared `&Wire` (avoids cloning primitive, string, instance and object variants for each client of a session)
pub(super) fn delivered_ref(lua: &Lua, engine: &Engine, wire: &Wire, map: &dyn Fn(InstanceId) -> Option<InstanceId>) -> LuaResult<Value> {
    Ok(match wire {
        Wire::Nil => Value::Nil,
        Wire::Bool(flag) => Value::Bool(*flag),
        Wire::Number(number) => Value::Number(*number),
        Wire::Vector([x, y, z]) => Value::Vector3(dom::Vector3::new(*x, *y, *z)),
        Wire::String(text) => Value::String(text.clone()),
        Wire::Instance(id) => map(*id).map_or(Value::Nil, Value::Instance),
        Wire::Value(value) => value.clone(),
        Wire::Table(_) | Wire::Numbers(_) | Wire::Buffer(_) | Wire::Handle(_) => {
            let mut kept = wire.clone();
            map_instances(&mut kept, map);
            Value::Lua(Box::new(LuaValue::UserData(lua.create_userdata(Delivered(Rc::new(kept)))?)))
        }
        Wire::Random(_) | Wire::TweenInfo { .. } | Wire::DateTime(_) | Wire::User(_) | Wire::ColorKeypoint(_) | Wire::NumberKeypoint(_) | Wire::Proxy { .. } => {
            Value::Lua(Box::new(object(lua, engine, wire)?))
        }
    })
}

/// A value rebuilt now in the receiver's VM (a RemoteFunction's results and arguments go straight to their thread)
pub fn rebuilt(lua: &Lua, engine: &Engine, wire: &Wire, map: &dyn Fn(InstanceId) -> Option<InstanceId>) -> LuaResult<LuaValue> {
    match wire {
        Wire::Table(_) | Wire::Numbers(_) => super::copier::rebuild_table(lua, engine, wire, map),
        Wire::Buffer(bytes) => lua.create_buffer(&bytes[..]).map(LuaValue::Buffer),
        Wire::Nil => Ok(LuaValue::Nil),
        Wire::Bool(flag) => Ok(LuaValue::Boolean(*flag)),
        Wire::Number(number) => Ok(LuaValue::Number(*number)),
        Wire::String(text) => lua.create_string(text.as_bytes()).map(LuaValue::String),
        Wire::Handle(target) => crate::lua::types::instance_handle(lua, engine, target.and_then(map)),
        other => {
            let value = delivered_ref(lua, engine, other, map)?;
            crate::lua::convert::to_lua(lua, engine, &value)
        }
    }
}

/// A Random, TweenInfo, DateTime, User, keypoint or prelude proxy made in the receiver's VM (a value of its own: no handler shares
/// another's)
fn object(lua: &Lua, engine: &Engine, wire: &Wire) -> LuaResult<LuaValue> {
    use crate::lua::types::{LDateTime, LTweenInfo};
    Ok(match wire {
        Wire::Random(state) => LuaValue::UserData(lua.create_any_userdata(crate::lua::types::random_with_state(engine, *state))?),
        Wire::TweenInfo { time, style, direction, repeats, reverses, delay } => LuaValue::UserData(lua.create_any_userdata(LTweenInfo {
            time: LuaValue::Number(*time),
            easing_style: *style,
            easing_direction: *direction,
            repeat_count: LuaValue::Number(*repeats),
            reverses: *reverses,
            delay_time: LuaValue::Number(*delay),
        })?),
        Wire::DateTime(millis) => LuaValue::UserData(lua.create_any_userdata(LDateTime(*millis))?),
        Wire::User(user) => crate::lua::users::value(lua, *user)?,
        Wire::ColorKeypoint(keypoint) => LuaValue::UserData(lune_roblox::datatypes::create::color_sequence_keypoint(lua, *keypoint)?),
        Wire::NumberKeypoint(keypoint) => LuaValue::UserData(lune_roblox::datatypes::create::number_sequence_keypoint(lua, *keypoint)?),
        Wire::Proxy { kind, fields } => {
            let list = lua.create_table_with_capacity(fields.len(), 0)?;
            for (index, field) in fields.iter().enumerate() {
                list.raw_set(index + 1, rebuilt(lua, engine, field, &|_| None)?)?;
            }
            let make: LuaFunction = engine.prelude().exports.get("ProxyFromFields")?;
            crate::lua::shared_table::engine_work(engine, || make.call::<LuaValue>((&**kind, list)))?
        }
        _ => LuaValue::Nil,
    })
}

/// What a call's arguments come to on the network, for UnreliableRemoteEvent's ceiling ([`UNRELIABLE_LIMIT`]). Measured
/// (tools/parity/probes/loopback/remote_limits.luau, a sweep across the cutoff): a string costs 1 + its length's varint + its
/// bytes, a number 9, a table 1 + its count's varint + its entries (a dictionary's keys as strings), an instance reference 6,
/// and a buffer [`buffer_size`]. Not measured, taken from those: nil and booleans 1 and 2, a vector 13, other values their
/// datatype's float count times 4 plus 1.
pub fn encoded_size(values: &[Wire]) -> usize {
    let raw: usize = values.iter().map(|wire| size_of(wire, false)).sum();
    // (a buffer is never sent larger than it is: only a call past the ceiling as it is needs its buffers compressed)
    if raw <= UNRELIABLE_LIMIT { raw } else { values.iter().map(|wire| size_of(wire, true)).sum() }
}

/// A buffer's bytes on the network: 1 + its length's varint, then the varint of its Zstandard frame's length (level 1, the
/// content size written, no checksum) and the frame when that is smaller than the buffer, else a 0 and the bytes as they are.
/// Measured each way, both sides alike (Studio 0.747, tools/parity/probes/loopback/buffer_sizes.luau: 144 sizes of repeated,
/// patterned, random and part-random buffers, alone and many to a table, to the byte from the sender's "went over by" count):
/// 1,000,000 zero bytes pass the ceiling, 20 zero bytes cost 20, 20 random bytes 23.
pub fn buffer_size(bytes: &[u8]) -> usize {
    let raw = 2 + varint(bytes.len()) + bytes.len();
    if bytes.is_empty() {
        return raw;
    }
    match zstd::bulk::compress(bytes, 1) {
        Ok(frame) if 1 + varint(bytes.len()) + varint(frame.len()) + frame.len() < raw => 1 + varint(bytes.len()) + varint(frame.len()) + frame.len(),
        _ => raw,
    }
}

/// The UnreliableRemoteEvent ceiling: 1000 bytes of arguments (Roblox's documentation, and the measured cutoffs)
pub const UNRELIABLE_LIMIT: usize = 1000;

fn varint(value: usize) -> usize {
    varint_wide(value as u64)
}

fn varint_wide(value: u64) -> usize {
    let mut bytes = 1;
    let mut rest = value >> 7;
    while rest > 0 {
        bytes += 1;
        rest >>= 7;
    }
    bytes
}

/// `compress`: a buffer as the network compresses it ([`buffer_size`]), else as it is
fn size_of(wire: &Wire, compress: bool) -> usize {
    match wire {
        Wire::Nil => 1,
        Wire::Bool(_) => 2,
        Wire::Number(_) => 9,
        Wire::Vector(_) => 13,
        Wire::String(text) => 1 + varint(text.len()) + text.len(),
        Wire::Buffer(bytes) if compress => buffer_size(bytes),
        Wire::Buffer(bytes) => 2 + varint(bytes.len()) + bytes.len(),
        Wire::Instance(_) | Wire::Handle(_) => 6,
        Wire::Value(value) => 1 + 4 * floats_of(value),
        Wire::Random(_) => 17,
        Wire::TweenInfo { .. } => 1 + 8 * 4 + 3,
        Wire::DateTime(_) => 9,
        // (measured, user_remotes.luau: the domain type a byte, its id, the user's and the user id varints, a negative one's as short)
        Wire::User(user) => 2 + user.sent().iter().map(|&number| varint_wide(((number << 1) ^ (number >> 63)) as u64)).sum::<usize>(),
        // (not measured: their floats, as a datatype's; a proxy's fields)
        Wire::ColorKeypoint(_) => 1 + 4 * 5,
        Wire::NumberKeypoint(_) => 1 + 4 * 3,
        Wire::Proxy { fields, .. } => 1 + fields.iter().map(|field| size_of(field, compress)).sum::<usize>(),
        Wire::Numbers(nums) => 1 + varint(nums.len()) + nums.len() * 9,
        Wire::Table(entries) => {
            1 + varint(entries.len())
                + entries
                    .iter()
                    .map(|(key, item)| match key {
                        Key::Index(_) => size_of(item, compress),
                        Key::Name(name) => 1 + varint(name.len()) + name.len() + size_of(item, compress),
                    })
                    .sum::<usize>()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A buffer's cost against the ceiling, as the sender's "went over by" counts gave it (Studio 0.747, buffer_sizes.luau): raw
    /// when compression does not make it smaller, else its Zstandard frame's
    #[test]
    fn a_buffer_costs_its_compressed_frame_when_that_is_smaller() {
        let random = |size: usize, seed: u32| {
            let mut state = seed;
            (0..size).map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state % 256) as u8
            }).collect::<Vec<u8>>()
        };
        assert_eq!(buffer_size(&random(979, 979)), 983, "random bytes cost themselves and 4");
        assert_eq!(buffer_size(&random(20, 1)), 23);
        assert_eq!(buffer_size(&[0; 20]), 20, "20 zero bytes compress to a 17-byte frame");
        assert_eq!(buffer_size(&[0; 2000]), 23);
        assert!(buffer_size(&[0; 1_000_000]) < UNRELIABLE_LIMIT, "a million zero bytes pass the ceiling");
        assert_eq!(buffer_size(&[]), 3);
        // (a call under the ceiling as it is is never compressed: its size is the raw one)
        assert_eq!(encoded_size(&[Wire::Buffer(vec![0; 900].into())]), 904);
        assert_eq!(encoded_size(&[Wire::Number(1.0), Wire::Number(2.0), Wire::Buffer(vec![0; 2000].into())]), 18 + 23);
    }
}

/// How many float32s a datatype holds (its encoding's size: not measured)
fn floats_of(value: &Value) -> usize {
    match value {
        Value::EnumItem(_) => 1,
        Value::UDim(_) => 2,
        Value::UDim2(_) => 4,
        Value::Vector2(_) => 2,
        Value::Vector3(_) | Value::Color3(_) => 3,
        Value::Rect(_) => 4,
        Value::NumberRange(_) => 2,
        Value::NumberSequence(sequence) => 3 * sequence.keypoints.len() + 1,
        Value::ColorSequence(sequence) => 4 * sequence.keypoints.len() + 1,
        Value::Dom(variant) => match &**variant {
            Variant::CFrame(_) => 12,
            Variant::Ray(_) => 6,
            _ => 4,
        },
        _ => 4,
    }
}

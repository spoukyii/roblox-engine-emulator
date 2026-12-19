//! What BindableEvent:Fire and BindableFunction:Invoke pass on. Measured in a playing client (Studio 0.744,
//! tools/parity/probes/signals.luau, each capture taken twice):
//!
//! - Every table is copied: once when it is sent (so a change the sender makes afterwards does not arrive), and
//!   again for each receiver, so every handler, waiting thread and Invoke caller gets a table of its own. Shared
//!   subtables and a table passed twice become separate copies. Metatables and freezing are dropped.
//! - A table whose border (`#t`) is not 0 is copied as an array: indices 1 to `#t`, holes kept, every other key
//!   dropped (`{1, 2, Key = "v"}` arrives as `{1, 2}`, `{[1] = "a", [3] = "c"}` as `{"a"}`).
//! - Any other table is copied as a dictionary whose keys all become strings: a number truncated to a 64-bit
//!   integer (`1.5` -> `"1"`, `-9223372036854775808` when out of range), any other key `<Type> (text)`, its text
//!   tostring's: an Instance `<Instance> (Name)`, an InstanceHandle `<InstanceRef> (Name)` (`<InstanceRef> (nil)` for a
//!   handle of none; Studio 0.748), a function `<Function> (function: 0x...)`, a table `<Table> (table: 0x...)` (or its
//!   `__tostring`'s text), a vector `<Vector3> (1, 2, 3)`, an EnumItem `<token> (Enum.Material.Plastic)`, a buffer
//!   `<Buffer> (buffer: 0x...)`, the other datatypes by their typeof but for the few [`key_type`] names otherwise (a CFrame
//!   `<CoordinateFrame> (...)`). Keys that end up equal keep the later one in iteration order. A boolean or thread key is
//!   an error, `Invalid table key type used`. A key's `__tostring` runs on the sending thread, once for each key, and an
//!   error it raises ends the copy: the sending call raises it as it was raised (a table as that table; a yield is `thread
//!   is not yieldable`) and sends nothing, the first such key's alone. So does the table's `next` from that key when its
//!   `__tostring` took the key out of the table (`invalid key to 'next'` after a `table.clear`): [`key_name`].
//! - A table that contains itself is an error, `tables cannot be cyclic`.
//! - The copy walks a table on the Lua stack above the call's own values: the outermost table sits at the height of the
//!   call's frame (`self` and the arguments of Fire and Invoke, the results of an Invoke's callback), a table inside an
//!   array one slot above its parent, one inside a dictionary two (its key below it). A table that would sit above
//!   [`STACK_LIMIT`] is an error, `Max lua stack size reached`, raised before a cycle through it is found; the outermost
//!   table is never refused, whatever the arguments around it. So Fire takes an array nested 299 deep alone and 298
//!   after another argument, a dictionary 150 deep, and a callback may return an array 300 deep (measured in a 0.747
//!   playing client and server, tools/parity/probes/table_depth.luau). Remotes, data stores and MessagingService walk
//!   the same way from heights of their own (loopback/wire.rs, server.luau `Data`).
//! - A thread, or a userdata of a script's own (newproxy's; measured at top level, 0.747), arrives as nil (in an array it leaves a
//!   hole, in a dictionary its entry is dropped); a buffer as a
//!   new buffer with the same bytes; a SharedTable as a new handle of the same table (Studio 0.748, [`rebuild`]), an
//!   InstanceHandle as a new handle of the same instance, or of none (Studio 0.748: `==` to the one sent, not rawequal, at
//!   top level and in a table, Fire and Invoke alike); everything else (functions, Instances, datatypes, strings) as it is.
//! - The copy takes time in proportion to what it makes, a shared table counted each time it appears, and has no limit
//!   of its own (a 0.747 playing client, one table of 1,000 numbers held 3,000 times: Fire 38 ms and each handler's copy
//!   33 ms more; held 10,000 times, Fire 0.34 s). Since one small table may stand for a copy of any size (one holding the
//!   same 100,000-item table 100,000 times is 10^10 values), ree stops a copy past [`COPY_VALUES`] values or
//!   [`COPY_BYTES`] bytes with [`too_large`]'s error, a guard of its own ([`Tally`]).
//!
//! Keys measured in a 0.747 playing client and server, Fire, Invoke, JSONEncode and the remotes alike
//! (tools/parity/probes/table_keys.luau, loopback/remote_keys.luau): every datatype a script can make, and keys whose
//! `__tostring` returns a number, a string, nil, a boolean or a table, raises a string, a table, nil or a number, yields,
//! fails in its own code, or clears the table or takes its own entry out of it.

use mlua::{ffi, prelude::*};
use std::ffi::{c_int, c_void};
use std::rc::Rc;

use super::{Flow, Ret, raise};
use crate::{Engine, value::Value};

/// Why a copy stopped: the engine's own error, or one a script's code raised while the copy ran (a dictionary key's
/// `__tostring`), which the call raises as it was raised (a table as that table, nil as nil).
#[derive(Debug)]
pub enum Refused {
    Message(String),
    Raised(LuaValue),
}

impl From<String> for Refused {
    fn from(message: String) -> Self {
        Refused::Message(message)
    }
}

impl Refused {
    /// The error the engine call raises
    pub fn raise<T>(self) -> Result<T, Flow> {
        match self {
            Refused::Message(message) => raise(message),
            Refused::Raised(value) => Err(Flow::Raised(value)),
        }
    }

    /// The error as text, where only text goes on (a RemoteFunction's answer to its caller): a raised string's text, any
    /// other raised value's empty text (as a RemoteFunction answers a callback's table error)
    pub fn text(self) -> String {
        match self {
            Refused::Message(message) => message,
            Refused::Raised(LuaValue::String(text)) => text.to_string_lossy(),
            Refused::Raised(_) => String::new(),
        }
    }
}

/// A sent value as its receivers rebuild it.
pub enum Sent {
    /// nil, a boolean, number, string, function, Instance, vector or other userdata: passed as it is
    Value(LuaValue),
    /// A buffer: a new one with these bytes for each receiver
    Buffer(Rc<[u8]>),
    /// A table: its entries, keys already converted, in the order they are set
    Table(Vec<(Key, Sent)>),
}

pub enum Key {
    Index(i64),
    Name(Vec<u8>),
}

/// The engine value of a sent table or buffer: each conversion to Luau (convert::to_lua) rebuilds a new copy.
pub struct Copied(pub Rc<Sent>);

impl LuaUserData for Copied {}

/// The highest slot of the Lua stack a copied table may sit at ([`nested_height`]); one higher is [`STACK_FULL`].
pub const STACK_LIMIT: usize = 300;

/// The error of a table nested too deep for the stack.
pub const STACK_FULL: &str = "Max lua stack size reached";

/// ree's guard on one copy: the values an engine call's copy may make (each argument, each array slot walked, holes
/// included, and each dictionary entry, a table counted each time it appears). Roblox has no limit but memory (10,000,000
/// values crossed Fire, Invoke, a ValueCurveKey and JSONEncode in a 0.747 client: the module's notes); this is hundreds of
/// times what a game sends, and ree's copy of this many holds about half a gigabyte.
pub const COPY_VALUES: u64 = 1 << 22;

/// ree's guard on the bytes one copy makes: the strings and dictionary keys it writes out and buffers' bytes (a string a
/// bindable passes on is shared, not counted); as much as one Luau string may hold.
pub const COPY_BYTES: u64 = 1 << 30;

/// What one engine call's copy has made so far, against ree's guard ([`COPY_VALUES`], [`COPY_BYTES`]). Every copy of script
/// tables counts as it goes (this module's, loopback/copier.rs and wire.rs, services/json.rs; server.luau `Data` keeps a
/// count of its own), so a table copied once for each place it appears stops at the guard; a SharedTable conversion checks a
/// table's slots against it before it walks them, and counts the empty ones it walks and the trie slots a deep copy copies
/// (lua/shared_table.rs).
#[derive(Default)]
pub struct Tally {
    pub values: u64,
    pub bytes: u64,
}

impl Tally {
    /// One more value copied, making `bytes` bytes: [`too_large`]'s error past the guard
    #[inline]
    pub fn add(&mut self, bytes: usize) -> Result<(), String> {
        self.values += 1;
        self.bytes += bytes as u64;
        if self.values > COPY_VALUES || self.bytes > COPY_BYTES { Err(self.too_large()) } else { Ok(()) }
    }

    /// `count` more values made at once (the empty slots a SharedTable conversion walks, the slots of a node its deep copy
    /// copies): [`too_large`]'s error past the guard
    #[inline]
    pub fn add_values(&mut self, count: u64) -> Result<(), String> {
        self.values += count;
        if self.values > COPY_VALUES { Err(self.too_large()) } else { Ok(()) }
    }

    /// Whether `count` more values would still be within the guard, counting nothing: [`too_large`]'s error when they would not
    /// (a SharedTable conversion's check of a table's slots, read at once, before it walks them)
    #[inline]
    pub fn check_values(&self, count: u64) -> Result<(), String> {
        if self.values.saturating_add(count) > COPY_VALUES { Err(too_large(COPY_VALUES, "values")) } else { Ok(()) }
    }

    /// `bytes` more bytes made beside a value (a dictionary key JSONEncode writes): [`too_large`]'s error past the guard
    #[inline]
    pub fn add_bytes(&mut self, bytes: usize) -> Result<(), String> {
        self.bytes += bytes as u64;
        if self.bytes > COPY_BYTES { Err(self.too_large()) } else { Ok(()) }
    }

    #[cold]
    fn too_large(&self) -> String {
        if self.values > COPY_VALUES { too_large(COPY_VALUES, "values") } else { too_large(COPY_BYTES, "bytes") }
    }
}

/// The most entries a copy reserves ahead for an array: a table's border (`#t`) can stand for an array part far larger than
/// what it holds (`table.create(n)` with only its last slot set), so a longer array's copy grows as it fills
pub const PRESIZE_LIMIT: usize = 1 << 16;

/// The error of a copy past ree's guard ([`Tally`]): more than `limit` `what` (values, bytes)
pub fn too_large(limit: u64, what: &str) -> String {
    format!("ree: this copy would make more than {limit} {what} (a table is copied once for each place it appears)")
}

/// The stack height of a table found inside one at `height`: an array's item sits one slot above it, a dictionary's value
/// two (above its key); an error when that is above [`STACK_LIMIT`].
pub fn nested_height(height: usize, array: bool) -> Result<usize, String> {
    let nested = height + if array { 1 } else { 2 };
    if nested > STACK_LIMIT { Err(STACK_FULL.into()) } else { Ok(nested) }
}

/// A value as it is sent: an error when a table cannot be (cyclic, nested too deep, or a key of a kind that cannot be
/// sent). `height`: the call's frame, where the value's outermost table sits (the module's notes).
/// `tally`: what the call's copy has made so far, its other values' included ([`Tally`]).
pub fn capture(lua: &Lua, engine: &Engine, value: &LuaValue, height: usize, tally: &mut Tally) -> Result<Sent, Refused> {
    let mut has_function = false;
    capture_checked(lua, engine, value, height, tally, &mut has_function)
}

/// [`capture`], setting `*has_function` if any captured value (at top level or inside a table) is a function.
pub(crate) fn capture_checked(
    lua: &Lua,
    engine: &Engine,
    value: &LuaValue,
    height: usize,
    tally: &mut Tally,
    has_function: &mut bool,
) -> Result<Sent, Refused> {
    tally.add(buffer_bytes(value))?;
    Ok(capture_value(lua, engine, value, height, &mut Vec::new(), tally, has_function)?.unwrap_or(Sent::Value(LuaValue::Nil)))
}

/// The bytes a copy of `value` makes: a buffer's
#[inline]
fn buffer_bytes(value: &LuaValue) -> usize {
    if let LuaValue::Buffer(buffer) = value { buffer.len() } else { 0 }
}

/// `None`: a value that does not arrive (a thread).
fn capture_value(
    lua: &Lua,
    engine: &Engine,
    value: &LuaValue,
    height: usize,
    ancestors: &mut Vec<*const c_void>,
    tally: &mut Tally,
    has_function: &mut bool,
) -> Result<Option<Sent>, Refused> {
    Ok(Some(match value {
        LuaValue::Thread(_) => return Ok(None),
        // (a userdata of a script's own, newproxy's, arrives as nil too: measured at top level, a 0.747 playing client's
        // BindableEvent and Actor message alike, tools/parity/probes/actor_message_args.luau)
        LuaValue::UserData(_) if super::typeof_value(engine, value) == "userdata" => return Ok(None),
        LuaValue::Table(table) => capture_table(lua, engine, table, height, ancestors, tally, has_function)?,
        LuaValue::Buffer(buffer) => Sent::Buffer(buffer.to_vec().into()),
        other => {
            if matches!(other, LuaValue::Function(_)) {
                *has_function = true;
            }
            // (a SharedTable sent is marked, at top level and in a table, Invoke's results too: shared_table.rs `mark_value`,
            // measured; a ValueCurveKey's Value, copied alike, not measured)
            super::shared_table::mark_value(other);
            Sent::Value(other.clone())
        }
    }))
}

fn capture_table(
    lua: &Lua,
    engine: &Engine,
    table: &LuaTable,
    height: usize,
    ancestors: &mut Vec<*const c_void>,
    tally: &mut Tally,
    has_function: &mut bool,
) -> Result<Sent, Refused> {
    let pointer = table.to_pointer();
    if ancestors.contains(&pointer) {
        return Err(Refused::Message("tables cannot be cyclic".into()));
    }
    ancestors.push(pointer);
    let entries = capture_entries(lua, engine, table, height, ancestors, tally, has_function);
    ancestors.pop();
    Ok(Sent::Table(entries?))
}

/// The copy of a value held by a table at `height`: a table is checked against the stack ([`nested_height`]) before it is
/// walked, so one too deep is refused before a cycle through it is found
#[allow(clippy::too_many_arguments)]
fn capture_item(
    lua: &Lua,
    engine: &Engine,
    item: &LuaValue,
    height: usize,
    array: bool,
    ancestors: &mut Vec<*const c_void>,
    tally: &mut Tally,
    has_function: &mut bool,
) -> Result<Option<Sent>, Refused> {
    let height = if matches!(item, LuaValue::Table(_)) { nested_height(height, array)? } else { height };
    capture_value(lua, engine, item, height, ancestors, tally, has_function)
}

fn capture_entries(
    lua: &Lua,
    engine: &Engine,
    table: &LuaTable,
    height: usize,
    ancestors: &mut Vec<*const c_void>,
    tally: &mut Tally,
    has_function: &mut bool,
) -> Result<Vec<(Key, Sent)>, Refused> {
    let mut entries = Vec::new();
    let length = table.raw_len();
    if length > 0 {
        // Walk array slots directly on the C stack so nil/thread/primitive/buffer elements avoid
        // per-element mlua registry refs; pause onto `raw_get` + `capture_item` only for tables,
        // strings, functions, and userdata.
        let mut cursor = 1usize;
        while cursor <= length {
            let mut pause_at: Option<usize> = None;
            let mut refused: Option<Refused> = None;
            unsafe {
                lua.exec_raw::<()>(table, |state| {
                    while cursor <= length {
                        let kind = ffi::lua_rawgeti_(state, 1, cursor as c_int);
                        match kind {
                            ffi::LUA_TNIL | ffi::LUA_TTHREAD => {
                                ffi::lua_pop(state, 1);
                                // (every slot, a hole too: walking it is the copy's work)
                                if let Err(msg) = tally.add(0) {
                                    refused = Some(Refused::Message(msg));
                                    return;
                                }
                            }
                            ffi::LUA_TBOOLEAN => {
                                let b = ffi::lua_toboolean(state, -1) != 0;
                                ffi::lua_pop(state, 1);
                                if let Err(msg) = tally.add(0) {
                                    refused = Some(Refused::Message(msg));
                                    return;
                                }
                                entries.push((Key::Index(cursor as i64), Sent::Value(LuaValue::Boolean(b))));
                            }
                            ffi::LUA_TNUMBER => {
                                let n = ffi::lua_tonumber(state, -1);
                                ffi::lua_pop(state, 1);
                                if let Err(msg) = tally.add(0) {
                                    refused = Some(Refused::Message(msg));
                                    return;
                                }
                                entries.push((Key::Index(cursor as i64), Sent::Value(LuaValue::Number(n))));
                            }
                            ffi::LUA_TVECTOR => {
                                let v = ffi::lua_tovector(state, -1);
                                let vec = mlua::Vector::new(*v, *v.add(1), *v.add(2));
                                ffi::lua_pop(state, 1);
                                if let Err(msg) = tally.add(0) {
                                    refused = Some(Refused::Message(msg));
                                    return;
                                }
                                entries.push((Key::Index(cursor as i64), Sent::Value(LuaValue::Vector(vec))));
                            }
                            ffi::LUA_TBUFFER => {
                                let mut len = 0usize;
                                let ptr = ffi::lua_tobuffer(state, -1, &mut len) as *const u8;
                                if let Err(msg) = tally.add(len) {
                                    ffi::lua_pop(state, 1);
                                    refused = Some(Refused::Message(msg));
                                    return;
                                }
                                let bytes = if len == 0 { &[] } else { std::slice::from_raw_parts(ptr, len) };
                                let copied: Rc<[u8]> = Rc::from(bytes);
                                ffi::lua_pop(state, 1);
                                entries.push((Key::Index(cursor as i64), Sent::Buffer(copied)));
                            }
                            _ => {
                                ffi::lua_pop(state, 1);
                                pause_at = Some(cursor);
                                return;
                            }
                        }
                        cursor += 1;
                    }
                })
            }
            .map_err(|error| error.to_string())?;
            if let Some(err) = refused {
                return Err(err);
            }
            if let Some(index) = pause_at {
                let item: LuaValue = table.raw_get(index).map_err(|error| error.to_string())?;
                tally.add(buffer_bytes(&item))?;
                if !item.is_nil()
                    && let Some(copy) = capture_item(lua, engine, &item, height, true, ancestors, tally, has_function)?
                {
                    entries.push((Key::Index(index as i64), copy));
                }
                cursor = index + 1;
            }
        }
        return Ok(entries);
    }
    for pair in table.pairs::<LuaValue, LuaValue>() {
        let (key, item) = pair.map_err(|error| error.to_string())?;
        let key = key_name(lua, engine, table, &key)?;
        tally.add(key.len() + buffer_bytes(&item))?;
        if let Some(copy) = capture_item(lua, engine, &item, height, false, ancestors, tally, has_function)? {
            entries.push((Key::Name(key), copy));
        }
    }
    Ok(entries)
}

/// A dictionary key of `table` as the receiver sees it (always a string: the module's notes). HttpService:JSONEncode and a
/// localization table's arguments and values name their keys the same way (services/json.rs, services/localization.rs). A
/// key's text is tostring's, called in protected mode: the error it raises, as it was raised, is the copy's
/// ([`Refused::Raised`]). Where that ran a script's code (a table's or a newproxy's `__tostring`), the table's `next` from the
/// key is checked too, as a client's walk takes it next: `invalid key to 'next'` once the code took the key out of the table
/// (`table.clear`; setting its value to nil keeps it).
pub(crate) fn key_name(lua: &Lua, engine: &Engine, table: &LuaTable, key: &LuaValue) -> Result<Vec<u8>, Refused> {
    let typeof_name;
    let (text, scripted) = match key {
        LuaValue::String(text) => return Ok(text.as_bytes().to_vec()),
        LuaValue::Integer(number) => return Ok(number.to_string().into_bytes()),
        LuaValue::Number(number) => return Ok(integer_of(*number).to_string().into_bytes()),
        LuaValue::Boolean(_) | LuaValue::Thread(_) => return Err(Refused::Message("Invalid table key type used".into())),
        LuaValue::Table(_) => ("Table", true),
        LuaValue::Function(_) => ("Function", false),
        LuaValue::Buffer(_) => ("Buffer", false),
        LuaValue::Vector(_) => ("Vector3", false),
        other => {
            typeof_name = super::typeof_value(engine, other);
            (key_type(&typeof_name), typeof_name == "userdata")
        }
    };
    let shown = match protected(engine, lua, "tostring", [key.clone()])? {
        LuaValue::String(shown) => shown.to_string_lossy(),
        _ => String::new(),
    };
    if scripted {
        protected(engine, lua, "next", [LuaValue::Table(table.clone()), key.clone()])?;
    }
    Ok(format!("<{text}> ({shown})").into_bytes())
}

/// The type a dictionary key's name gives a value whose typeof is `kind`: a client's own name for some types, the typeof for
/// the rest (measured in a 0.747 playing client and server: tools/parity/probes/table_keys.luau)
fn key_type(kind: &str) -> &str {
    match kind {
        "EnumItem" => "token",
        "InstanceHandle" => "InstanceRef",
        "CFrame" => "CoordinateFrame",
        "BrickColor" => "int",
        "Rect" => "Rect2D",
        "RBXScriptSignal" => "EventInstance",
        "RBXScriptConnection" => "Connection",
        // (an Enum, `Enum` itself, a RotationCurveKey and a newproxy)
        "Enum" | "Enums" | "RotationCurveKey" | "userdata" => "null",
        other => other,
    }
}

/// The library function `name` called with `args` in protected mode: its first result, or the error it raised, as it was
/// raised (charged what that raise costs a client beyond the call's own: cost.rs [`crate::cost::COPY_KEY_RAISED`])
fn protected<const N: usize>(engine: &Engine, lua: &Lua, name: &str, args: [LuaValue; N]) -> Result<LuaValue, Refused> {
    let failed = |error: LuaError| Refused::Message(error.to_string());
    let globals = lua.globals();
    let pcall: LuaFunction = globals.get("pcall").map_err(failed)?;
    let function: LuaFunction = globals.get(name).map_err(failed)?;
    let mut call = LuaMultiValue::with_capacity(N + 1);
    call.push_back(LuaValue::Function(function));
    call.extend(args);
    let mut results = pcall.call::<LuaMultiValue>(call).map_err(failed)?.into_iter();
    let ok = matches!(results.next(), Some(LuaValue::Boolean(true)));
    let first = results.next().unwrap_or(LuaValue::Nil);
    if ok {
        return Ok(first);
    }
    if let Ok(state) = engine.state.try_borrow() {
        state.sched.charge(crate::cost::COPY_KEY_RAISED);
    }
    Err(Refused::Raised(first))
}

/// A number key's integer, as a C cast on x86-64 makes it: toward zero, the least 64-bit integer when out of range.
fn integer_of(number: f64) -> i64 {
    if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&number) {
        number as i64
    } else {
        i64::MIN
    }
}

/// A receiver's copy of a sent value. A SharedTable arrives as a new handle of the same table, at top level and inside a table
/// (measured, Studio 0.748, a playing client: Fire, and Invoke's arguments and results, deliver one `==` to the one sent but not
/// rawequal, its tostring different; lua/shared_table.rs `handle`).
pub fn rebuild(lua: &Lua, sent: &Sent) -> LuaResult<LuaValue> {
    rebuild_with(lua, sent, false)
}

/// [`rebuild`] for a receiver in another VM than the sender's (lua/vms.rs): each function in it a new one that raises when called
pub fn rebuild_crossed(lua: &Lua, sent: &Sent) -> LuaResult<LuaValue> {
    rebuild_with(lua, sent, true)
}

fn rebuild_with(lua: &Lua, sent: &Sent, crossed: bool) -> LuaResult<LuaValue> {
    Ok(match sent {
        Sent::Value(LuaValue::Function(_)) if crossed => LuaValue::Function(super::vms::foreign(lua)?),
        Sent::Value(LuaValue::UserData(held)) if held.is::<super::shared_table::LSharedTable>() => {
            LuaValue::UserData(super::shared_table::fresh_handle(lua, held)?)
        }
        Sent::Value(LuaValue::UserData(held)) if held.is::<super::types::LInstanceHandle>() => super::types::copy_instance_handle(lua, held)?,
        Sent::Value(value) => match super::users::of(value) {
            Some(user) => super::users::value(lua, user)?,
            None => value.clone(),
        },
        Sent::Buffer(bytes) => LuaValue::Buffer(lua.create_buffer(&bytes[..])?),
        Sent::Table(entries) => {
            let indexed = entries.iter().filter(|(key, _)| matches!(key, Key::Index(_))).count();
            let table = lua.create_table_with_capacity(indexed, entries.len() - indexed)?;
            for (key, item) in entries {
                let item = rebuild_with(lua, item, crossed)?;
                match key {
                    Key::Index(index) => table.raw_set(*index, item)?,
                    Key::Name(name) => table.raw_set(lua.create_string(name)?, item)?,
                }
            }
            LuaValue::Table(table)
        }
    })
}

/// Pushes an mlua value onto `state` through the raw bridge, returning `Err(LuaError::StackError)`
/// instead of silently leaving the stack one slot short if the bridge push fails.
///
/// # Safety
/// `state` must be a live thread of `engine`'s VM.
#[inline]
unsafe fn push_bridged_checked<V: mlua::IntoLua>(state: *mut ffi::lua_State, engine: &Engine, value: V) -> LuaResult<()> {
    if unsafe { super::raw::push_bridged(state, engine, value) } {
        Ok(())
    } else {
        Err(LuaError::StackError)
    }
}

/// Pushes a rebuilt [`Sent`] directly onto `state`'s Luau stack without allocating per-entry mlua registry handles.
///
/// # Safety
/// `state` must be a live thread of `engine`'s VM and `engine`'s raw API must be installed.
unsafe fn push_sent_on_stack(state: *mut ffi::lua_State, lua: &Lua, engine: &Engine, sent: &Sent, crossed: bool) -> LuaResult<()> {
    #[cfg(debug_assertions)]
    let top_before = unsafe { ffi::lua_gettop(state) };
    unsafe {
        if ffi::lua_checkstack(state, 5) == 0 {
            return Err(LuaError::StackError);
        }
        match sent {
            Sent::Value(LuaValue::Function(_)) if crossed => super::vms::push_foreign(state),
            Sent::Value(LuaValue::Nil) => ffi::lua_pushnil(state),
            Sent::Value(LuaValue::Boolean(b)) => ffi::lua_pushboolean(state, c_int::from(*b)),
            Sent::Value(LuaValue::Integer(n)) => ffi::lua_pushinteger(state, *n),
            Sent::Value(LuaValue::Number(n)) => ffi::lua_pushnumber(state, *n),
            Sent::Value(LuaValue::Vector(v)) => ffi::lua_pushvector(state, v.x(), v.y(), v.z()),
            Sent::Value(LuaValue::String(s)) => {
                let bytes = s.as_bytes();
                ffi::lua_pushlstring_(state, bytes.as_ptr().cast(), bytes.len());
            }
            Sent::Value(LuaValue::UserData(held)) if held.is::<super::shared_table::LSharedTable>() => {
                let value = LuaValue::UserData(super::shared_table::fresh_handle(lua, held)?);
                push_bridged_checked(state, engine, &value)?;
            }
            Sent::Value(LuaValue::UserData(held)) if held.is::<super::types::LInstanceHandle>() => {
                let value = super::types::copy_instance_handle(lua, held)?;
                push_bridged_checked(state, engine, &value)?;
            }
            Sent::Value(value) => {
                if let Some(user) = super::users::of(value) {
                    let built = super::users::value(lua, user)?;
                    push_bridged_checked(state, engine, &built)?;
                } else {
                    push_bridged_checked(state, engine, value)?;
                }
            }
            Sent::Buffer(bytes) => {
                let ptr = ffi::lua_newbuffer(state, bytes.len()) as *mut u8;
                if !bytes.is_empty() {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
                }
            }
            Sent::Table(entries) => {
                let indexed = entries.iter().filter(|(key, _)| matches!(key, Key::Index(_))).count();
                ffi::lua_createtable(state, indexed as c_int, (entries.len() - indexed) as c_int);
                let table_idx = ffi::lua_gettop(state);
                for (key, item) in entries {
                    match key {
                        Key::Index(index) => {
                            if let Ok(index) = c_int::try_from(*index) {
                                push_sent_on_stack(state, lua, engine, item, crossed)?;
                                ffi::lua_rawseti_(state, table_idx, index);
                            } else {
                                ffi::lua_pushnumber(state, *index as f64);
                                push_sent_on_stack(state, lua, engine, item, crossed)?;
                                ffi::lua_rawset(state, table_idx);
                            }
                        }
                        Key::Name(name) => {
                            ffi::lua_pushlstring_(state, name.as_ptr().cast(), name.len());
                            push_sent_on_stack(state, lua, engine, item, crossed)?;
                            ffi::lua_rawset(state, table_idx);
                        }
                    }
                }
            }
        }
        #[cfg(debug_assertions)]
        debug_assert_eq!(ffi::lua_gettop(state), top_before + 1, "push_sent_on_stack must push exactly 1 value");
    }
    Ok(())
}

/// Engine-aware [`rebuild`] / [`rebuild_crossed`]: when crossing VMs, builds nested tables directly on the Luau C stack
/// via the raw bridge so foreign functions need no mlua registry handles; same-VM rebuilds stay on `rebuild_with`.
pub(crate) fn rebuild_in(lua: &Lua, engine: &Engine, sent: &Sent, crossed: bool) -> LuaResult<LuaValue> {
    if crossed && matches!(sent, Sent::Table(_)) && engine.lua.borrow().raw.is_some() {
        let state = lua.state();
        // SAFETY: `state` is the running thread of `engine`'s VM; stack height is restored on error.
        let top = unsafe { ffi::lua_gettop(state) };
        if let Err(err) = unsafe { push_sent_on_stack(state, lua, engine, sent, true) } {
            unsafe { ffi::lua_settop(state, top) };
            return Err(err);
        }
        match unsafe { super::raw::pop_bridged(state, engine) } {
            Some(Ok(value)) => return Ok(value),
            Some(Err(err)) => {
                unsafe { ffi::lua_settop(state, top) };
                return Err(err);
            }
            None => unsafe { ffi::lua_settop(state, top) },
        }
    }
    rebuild_with(lua, sent, crossed)
}

/// The engine value BindableEvent:Fire queues for an argument: a table or buffer as a [`Copied`] that every
/// receiver rebuilds, a SharedTable as one that gives every receiver a new handle ([`rebuild`]), a thread as nil, anything
/// else converted as usual. `height`: the call's frame (`self` and the arguments); `tally`: what the call's copy has made so
/// far ([`Tally`]).
pub fn sent_value(lua: &Lua, engine: &Engine, value: &LuaValue, height: usize, tally: &mut Tally) -> Result<Value, Refused> {
    let mut has_function = false;
    sent_value_checked(lua, engine, value, height, tally, &mut has_function)
}

/// [`sent_value`], also setting `*has_function` when the argument holds a function (at top level or inside a copied table).
pub(crate) fn sent_value_checked(
    lua: &Lua,
    engine: &Engine,
    value: &LuaValue,
    height: usize,
    tally: &mut Tally,
    has_function: &mut bool,
) -> Result<Value, Refused> {
    match value {
        LuaValue::Table(_) | LuaValue::Buffer(_) => {
            let sent = capture_checked(lua, engine, value, height, tally, has_function)?;
            let userdata = lua.create_userdata(Copied(Rc::new(sent))).map_err(|error| error.to_string())?;
            Ok(Value::Lua(Box::new(LuaValue::UserData(userdata))))
        }
        LuaValue::UserData(held) if held.is::<super::shared_table::LSharedTable>() => {
            super::shared_table::mark_value(value);
            let userdata = lua.create_userdata(Copied(Rc::new(Sent::Value(value.clone())))).map_err(|error| error.to_string())?;
            Ok(Value::Lua(Box::new(LuaValue::UserData(userdata))))
        }
        LuaValue::UserData(held) if held.is::<super::types::LInstanceHandle>() || held.is::<super::users::LUser>() => {
            let userdata = lua.create_userdata(Copied(Rc::new(Sent::Value(value.clone())))).map_err(|error| error.to_string())?;
            Ok(Value::Lua(Box::new(LuaValue::UserData(userdata))))
        }
        LuaValue::Thread(_) => Ok(Value::Nil),
        LuaValue::UserData(_) if super::typeof_value(engine, value) == "userdata" => Ok(Value::Nil),
        other => {
            if matches!(other, LuaValue::Function(_)) {
                *has_function = true;
            }
            Ok(super::convert::from_lua(other))
        }
    }
}

/// BindableFunction:Invoke's copy of its arguments and of the callback's results, and a ValueCurveKey's Value's: each
/// value's tables sitting at `height` (the call's frame: [`capture`]). With `priced`, charged what a client's copy into the engine
/// and back out costs (Invoke's: [`copy_price`] twice, the copy at the call and the receiver's).
pub fn copied(lua: &Lua, engine: &Engine, values: LuaMultiValue, height: usize, priced: bool) -> Ret {
    copied_for(lua, engine, values, height, priced, false)
}

/// [`copied`], for a receiver in another VM than the sender's when `crossed` (lua/vms.rs: each function a new one that raises)
pub fn copied_for(lua: &Lua, engine: &Engine, values: LuaMultiValue, height: usize, priced: bool, crossed: bool) -> Ret {
    if values.is_empty() {
        return Ok(values);
    }
    // Fast path when every value passes through without table/buffer/userdata copying or cross-VM wrapping.
    if values.len() <= COPY_VALUES as usize
        && values.iter().all(|value| match value {
            LuaValue::Nil
            | LuaValue::Boolean(_)
            | LuaValue::Integer(_)
            | LuaValue::Number(_)
            | LuaValue::Vector(_)
            | LuaValue::String(_) => true,
            LuaValue::Function(_) => !crossed,
            _ => false,
        })
    {
        if priced {
            let mut price = 0.0;
            for value in values.iter() {
                if let LuaValue::String(text) = value {
                    price += STRING_SENT + text.as_bytes().len() as f64 * BYTE_SENT;
                }
            }
            if price > 0.0 {
                let price = 2.0 * price;
                engine.state.borrow().sched.charge(price);
                crate::boundary::add_cost(price);
            }
        }
        return Ok(values);
    }
    let mut out = LuaMultiValue::with_capacity(values.len());
    let mut tally = Tally::default();
    let (mut price, mut tables) = (0.0, 0);
    for value in values.iter() {
        let sent = match capture(lua, engine, value, height, &mut tally) {
            Ok(sent) => sent,
            Err(refused) => return refused.raise(),
        };
        if priced {
            price += copy_price(&sent, true, &mut tables);
        }
        out.push_back(rebuild_in(lua, engine, &sent, crossed)?);
    }
    if tables > 0 {
        price += super::actors::MESSAGE_FIRST_TABLE;
    }
    if price > 0.0 {
        let price = 2.0 * price;
        engine.state.borrow().sched.charge(price);
        crate::boundary::add_cost(price);
    }
    Ok(out)
}

/// What BindableEvent:Fire's copy of its arguments costs a client past the call (roblox-sim 0.747, a headless playing client, six
/// sessions of 15-sample medians of 200 calls, nothing connected, beyond `Fire()`'s 0.064 us): 0.133 us when it has arguments and
/// 0.012 an argument (one number 0.145, three 0.169, ten 0.252; a boolean, an Instance or a Vector3 as a number), a string 0.02
/// and 0.0106 ns a byte (10 bytes 0.015 more than a number, 1,000 0.057, 10,000 0.116, 100,000 1.09), a buffer 0.1 and its bytes
/// at the same price (100 bytes 0.101, 100,000 1.16), and a table what SendMessage's copy of it costs (lua/actors.rs MESSAGE_*: an
/// empty one 0.156; its strings' and buffers' bytes as above). With a handler connected it costs what it does without one, past the
/// queueing (cost.rs signal_costs). BindableFunction:Invoke copies its arguments into the engine and out again for its callback,
/// and its callback's results so too: each copy [`copy_price`] (an Invoke of a 10-number table 0.80 us more than one of nothing, of
/// a 10-entry dictionary 1.80, a callback returning a 10-number table 0.77).
pub const FIRE_ARGUMENTS: f64 = 0.133e-6;
pub const FIRE_ARGUMENT: f64 = 0.012e-6;
pub const STRING_SENT: f64 = 0.02e-6;
pub const BUFFER_SENT: f64 = 0.1e-6;
pub const BYTE_SENT: f64 = 0.0106e-9;

/// BindableEvent:Fire's price for the arguments it sends ([`FIRE_ARGUMENTS`]), charged by both its paths (raw.rs Base::FireBindable,
/// services/mod.rs).
pub fn fire_price(arguments: &[Value]) -> f64 {
    if arguments.is_empty() {
        return 0.0;
    }
    let mut tables = 0;
    let mut price = FIRE_ARGUMENTS + arguments.len() as f64 * FIRE_ARGUMENT;
    for value in arguments {
        price += match value {
            Value::String(text) => STRING_SENT + text.as_bytes().len() as f64 * BYTE_SENT,
            Value::Lua(held) => match &**held {
                LuaValue::UserData(userdata) => userdata.borrow::<Copied>().map(|copied| copy_price(&copied.0, true, &mut tables)).unwrap_or(0.0),
                _ => 0.0,
            },
            _ => 0.0,
        };
    }
    if tables > 0 {
        price += super::actors::MESSAGE_FIRST_TABLE;
    }
    price
}

/// What a client's copy of `sent` costs ([`FIRE_ARGUMENTS`]): a table SendMessage's prices (each counted in `tables`), a string's
/// and a buffer's bytes [`BYTE_SENT`], a string that is an argument ([`STRING_SENT`]) and a buffer ([`BUFFER_SENT`]) more.
pub fn copy_price(sent: &Sent, top: bool, tables: &mut u32) -> f64 {
    use super::actors::{MESSAGE_ENTRY, MESSAGE_ITEM, MESSAGE_TABLE};
    match sent {
        Sent::Value(LuaValue::String(text)) => (if top { STRING_SENT } else { 0.0 }) + text.as_bytes().len() as f64 * BYTE_SENT,
        Sent::Value(_) => 0.0,
        Sent::Buffer(bytes) => BUFFER_SENT + bytes.len() as f64 * BYTE_SENT,
        Sent::Table(entries) => {
            *tables += 1;
            let mut price = MESSAGE_TABLE;
            for (key, item) in entries {
                price += if matches!(key, Key::Index(_)) { MESSAGE_ITEM } else { MESSAGE_ENTRY } + copy_price(item, false, tables);
            }
            price
        }
    }
}

/// The threads of BindableFunction callbacks (app data, made at the first callback set or run): by callback, the thread that set
/// it ([`callback_set`]) and, by the BindableFunction it is set on, the thread of its last run when that run returned
struct CallbackThreads {
    /// callback -> the thread that set it (weak keys)
    setters: LuaTable,
    /// callback -> { [BindableFunction] = thread } (weak keys)
    kept: LuaTable,
    /// Callback writes so far on this VM: a run reads it as it begins and as it returns, and looks at its own
    /// instance's last write only when it moved ([`written_since`])
    writes: std::cell::Cell<u64>,
    /// Each instance's last callback write, as [`CallbackThreads::writes`] counted it ([`callback_written`])
    written: std::cell::RefCell<rustc_hash::FxHashMap<crate::InstanceId, u64>>,
}

/// Ensures [`CallbackThreads`] is installed in `lua`'s app data (without cloning its tables).
#[inline]
fn ensure_callback_threads(lua: &Lua) -> LuaResult<()> {
    if lua.app_data_ref::<CallbackThreads>().is_some() {
        return Ok(());
    }
    init_callback_threads(lua)
}

#[cold]
#[inline(never)]
fn init_callback_threads(lua: &Lua) -> LuaResult<()> {
    let weak = lua.create_table()?;
    weak.raw_set("__mode", "k")?;
    let setters = lua.create_table()?;
    setters.set_metatable(Some(weak.clone()))?;
    let kept = lua.create_table()?;
    kept.set_metatable(Some(weak))?;
    lua.set_app_data(CallbackThreads { setters, kept, writes: std::cell::Cell::new(0), written: Default::default() });
    Ok(())
}

/// A callback member of `id` (OnInvoke, a RemoteFunction's) was written over `old`, the same function again too: the thread a run
/// of `old` kept on it goes to no later run, nor does the thread of a run going on now ([`run_own`])
pub(crate) fn callback_written(lua: &Lua, engine: &Engine, id: crate::InstanceId, old: &LuaValue) -> LuaResult<()> {
    let held = {
        let Some(threads) = lua.app_data_ref::<CallbackThreads>() else { return Ok(()) };
        let writes = threads.writes.get().wrapping_add(1);
        threads.writes.set(writes);
        threads.written.borrow_mut().insert(id, writes);
        if let LuaValue::Function(old) = old {
            threads.kept.raw_get::<Option<LuaTable>>(old)?
        } else {
            None
        }
    };
    if let Some(held) = held {
        held.raw_set(super::instance_value(lua, engine, id)?, LuaValue::Nil)?;
    }
    Ok(())
}

/// Whether `target`'s callback was written on this VM since `writes` read `began`
fn written_since(lua: &Lua, target: &LuaValue, began: u64) -> bool {
    let Some(threads) = lua.app_data_ref::<CallbackThreads>() else { return false };
    if threads.writes.get() == began {
        return false;
    }
    let LuaValue::UserData(target) = target else { return false };
    super::raw::instance_of_ud(target).and_then(|id| threads.written.borrow().get(&id).copied()).is_some_and(|at| at > began)
}

/// A callback member (OnInvoke) set to `value` by the running thread: the callback's thread takes that thread's memory category at
/// every run ([`run_own`])
pub(crate) fn callback_set(lua: &Lua, value: &LuaValue) -> LuaResult<()> {
    if let LuaValue::Function(callback) = value {
        ensure_callback_threads(lua)?;
        let threads = lua.app_data_ref::<CallbackThreads>().expect("callback threads");
        threads.setters.raw_set(callback, lua.current_thread())?;
    }
    Ok(())
}

/// R.RunOwn(Self, Callback, Finished, ...): a BindableFunction's callback run as a client runs it (measured, a 0.747 client and
/// server: tools/parity/probes/engine_threads.luau):
/// - on a thread of its own whose bottom it is, so `debug.info(2)` in it is nil, a traceback in it lists its own frames, and the
///   invoking thread is "normal" while it runs;
/// - on the thread its last run on this BindableFunction returned on, when that run returned without yielding or raising and no
///   write of the BindableFunction's callback came since that run began (a reused thread, rawequal to the one before), else a new
///   one: a run that replaced the callback, or set it again, keeps no thread, nor does a run after a write, the same function set
///   again included (measured, a 0.747 client and server: tools/parity/probes/callback_threads.luau);
/// - with the memory category of the thread that set the callback, as that thread has it now, at every run;
/// - an error it raises before it first yields is logged as an uncaught error is, with its own frames as the stack (scheduler.rs
///   report_callback_error, charged), and one raised after a yield is not.
///
/// Its outcome, packed as `table.pack(xpcall(...))` packs one, goes to `Finished`: now when it returns or raises without
/// yielding, else when its thread ends (scheduler.rs ThreadEnd::Invoke). A callback that coroutine.yields never ends, so its
/// caller waits for ever, as a client's does. A RemoteFunction's callback (OnServerInvoke, OnClientInvoke) runs by the same
/// rules, its `target` the remote (measured, a 0.747 play session's server and client:
/// tools/parity/probes/loopback/remote_callback_threads.luau); `nested`: run inside the resumption running now (an Invoke from a
/// script), else as a resumption of its own (a remote's call at the receive point); `current`: whether `target` still holds
/// `callback` when a run returns (a remote's run keeps its thread only then).
/// Acquires (reusing when possible) the thread for `callback` on `target`, prepares cross-VM arguments, and runs it.
fn start_own(
    lua: &Lua,
    engine: &Rc<Engine>,
    target: &LuaValue,
    callback: &LuaFunction,
    mut args: LuaMultiValue,
    nested: bool,
) -> LuaResult<(Option<LuaTable>, u64, LuaThread, bool, crate::scheduler::Ran)> {
    ensure_callback_threads(lua)?;
    let (held, began, kept_thread) = {
        let threads = lua.app_data_ref::<CallbackThreads>().expect("callback threads");
        let began = threads.writes.get();
        let held: Option<LuaTable> = threads.kept.raw_get(callback)?;
        let kept_thread = match &held {
            Some(held) => match held.raw_get::<Option<LuaThread>>(target)? {
                Some(thread) => {
                    held.raw_set(target, LuaValue::Nil)?;
                    Some(thread)
                }
                None => None,
            },
            None => None,
        };
        (held, began, kept_thread)
    };
    let reused = kept_thread.and_then(|thread| super::globals::reuse_thread(lua, &thread, callback).then_some(thread));
    let categories_active = super::globals::memory_categories_active();
    let thread = match reused {
        Some(thread) => {
            if categories_active {
                let setter: Option<LuaThread> = lua.app_data_ref::<CallbackThreads>().expect("callback threads").setters.raw_get(callback)?;
                super::globals::memory_category_from(lua, &thread, setter.as_ref());
            }
            thread
        }
        None => {
            let setter: Option<LuaThread> = lua.app_data_ref::<CallbackThreads>().expect("callback threads").setters.raw_get(callback)?;
            let thread = lua.create_thread(callback.clone())?;
            // (its setter's script globals and owner tag: a 0.747 client's OnInvoke reads the setting script's, scripts.rs)
            crate::scripts::adopt_if(lua, &thread, setter.as_ref());
            if categories_active {
                super::globals::memory_category_from(lua, &thread, setter.as_ref());
            }
            thread
        }
    };
    // (an Invoke from a script whose callback runs in another VM: what crosses, lua/vms.rs; remotes' calls carry no functions)
    let crossed = nested
        && super::vms::split(engine)
        && super::vms::running_vm_for(engine, lua) != super::vms::thread_vm_for(engine, lua, &thread);
    if crossed {
        super::vms::cross_args(lua, engine, &mut args)?;
    }
    let ran = if nested {
        crate::scheduler::resume_own(lua, engine, &thread, args, crate::scheduler::Report::Callback)
    } else {
        crate::scheduler::resume_apart(lua, engine, &thread, args, crate::scheduler::Report::Callback)
    };
    Ok((held, began, thread, crossed, ran))
}

fn keep_returned_thread(lua: &Lua, target: &LuaValue, callback: &LuaFunction, held: Option<LuaTable>, began: u64, thread: &LuaThread) -> LuaResult<()> {
    // SAFETY: `thread` returned cleanly; clear its stack so it reads "dead" and can be reused on the next run.
    unsafe { mlua::ffi::lua_settop(thread.state(), 0) };
    if !written_since(lua, target, began) {
        let held = match held {
            Some(held) => held,
            None => {
                let held = lua.create_table()?;
                lua.app_data_ref::<CallbackThreads>().expect("callback threads").kept.raw_set(callback, &held)?;
                held
            }
        };
        held.raw_set(target, thread)?;
    }
    Ok(())
}

/// Direct [`run_own`] for `RemoteFunction` callbacks (`nested = false`): on synchronous return or
/// raise, returns `Some((ok, results))` directly without allocating a per-call `finished` Lua
/// closure, an outcome table, or crossing Lua->Rust; only invokes `make_finished` if the callback yields.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_own_remote(
    lua: &Lua,
    engine: &Rc<Engine>,
    target: LuaValue,
    callback: LuaFunction,
    args: LuaMultiValue,
    current: &dyn Fn() -> bool,
    make_finished: impl FnOnce(&Lua) -> LuaResult<LuaFunction>,
) -> LuaResult<Option<(bool, LuaMultiValue)>> {
    let (held, began, thread, crossed, ran) = start_own(lua, engine, &target, &callback, args, false)?;
    match ran {
        crate::scheduler::Ran::Yielded => {
            let finished = make_finished(lua)?;
            engine.state.borrow_mut().sched.await_end(&thread, crate::scheduler::ThreadEnd::Invoke { finished, crossed });
            Ok(None)
        }
        crate::scheduler::Ran::Returned(values) => {
            if current() {
                keep_returned_thread(lua, &target, &callback, held, began, &thread)?;
            } else {
                // SAFETY: `thread` returned cleanly; clear its stack so it reads "dead".
                unsafe { mlua::ffi::lua_settop(thread.state(), 0) };
            }
            Ok(Some((true, values)))
        }
        crate::scheduler::Ran::Raised(err) => Ok(Some((false, LuaMultiValue::from_iter([err])))),
    }
}

/// Direct `R.RunOwn(Self, Callback, Caller, ...)` for `BindableFunction:Invoke`: returns
/// `(true, true, ...values)` on sync return, `(true, false, err)` on sync error, or `(false)` on
/// yield (queueing `InvokeHop` -> `InvokeResume` directly to `caller` when the callback ends),
/// avoiding the per-call Luau closure, Outcome table, `finished.call` re-entry, and `table.unpack`.
pub(crate) fn run_own_direct(
    lua: &Lua,
    engine: &Rc<Engine>,
    target: LuaValue,
    callback: LuaFunction,
    caller: Option<LuaThread>,
    args: LuaMultiValue,
) -> LuaResult<LuaMultiValue> {
    let (held, began, thread, crossed, ran) = start_own(lua, engine, &target, &callback, args, true)?;
    match ran {
        crate::scheduler::Ran::Yielded => {
            engine.state.borrow_mut().sched.await_end(&thread, crate::scheduler::ThreadEnd::InvokeCaller { caller, crossed });
            Ok(LuaMultiValue::from_iter([LuaValue::Boolean(false)]))
        }
        crate::scheduler::Ran::Returned(mut values) => {
            keep_returned_thread(lua, &target, &callback, held, began, &thread)?;
            if crossed && values.iter().any(|value| matches!(value, LuaValue::Function(_) | LuaValue::Table(_))) {
                super::vms::cross_next();
            }
            values.push_front(LuaValue::Boolean(true));
            values.push_front(LuaValue::Boolean(true));
            Ok(values)
        }
        crate::scheduler::Ran::Raised(err) => Ok(LuaMultiValue::from_iter([LuaValue::Boolean(true), LuaValue::Boolean(false), err])),
    }
}

#[cfg(test)]
mod tests {
    use mlua::{ffi, prelude::*};

    use super::{COPY_BYTES, COPY_VALUES, Key, Sent, Tally, push_sent_on_stack, too_large};
    use crate::{Engine, Options};

    /// A copy's tally passes the guard's last value and refuses the next, and refuses a byte past [`COPY_BYTES`] with or
    /// without a value; server.luau's walk keeps the same guard
    #[test]
    fn a_copy_stops_one_past_rees_guard() {
        let mut tally = Tally { values: COPY_VALUES - 1, bytes: 0 };
        assert_eq!(tally.add(0), Ok(()));
        assert_eq!(tally.add(0), Err(too_large(COPY_VALUES, "values")));
        let mut tally = Tally::default();
        assert_eq!(tally.add(COPY_BYTES as usize), Ok(()));
        assert_eq!(tally.add_bytes(1), Err(too_large(COPY_BYTES, "bytes")));
        let mut tally = Tally::default();
        assert_eq!(tally.add(COPY_BYTES as usize + 1), Err(too_large(COPY_BYTES, "bytes")));
        let line = include_str!("server.luau").lines().find(|line| line.starts_with("local COPY_VALUES = ")).expect("server.luau's guard");
        assert_eq!(line.trim_end(), format!("local COPY_VALUES = {COPY_VALUES}"));
    }

    /// `globals::ReuseBridge` shares ownership of the bridge table's `LuaRegistryKey` via `Rc<BridgeSlot>`,
    /// so dropping `raw::Api` while the VM lives cannot free or recycle the registry slot.
    #[test]
    fn reuse_bridge_survives_dropping_raw_api() {
        let engine = Engine::new(Options::default()).expect("engine");
        let lua = Lua::new();
        crate::lua::start(&lua, &engine).expect("start");
        let f1: LuaFunction = lua.load("return function(x) return x + 1 end").eval().expect("f1");
        let f2: LuaFunction = lua.load("return function(x) return x * 10 end").eval().expect("f2");
        let thread = lua.create_thread(f1).expect("thread");
        assert_eq!(thread.resume::<i64>(2).expect("first run"), 3);
        assert_eq!(thread.status(), LuaThreadStatus::Finished);

        // Drop `raw::Api` while the VM stays alive, then churn registry slots so any unreffed slot would be recycled.
        engine.lua.borrow_mut().raw = None;
        let _decoys: Vec<LuaRegistryKey> = (0..64).map(|n| lua.create_registry_value(n).expect("decoy")).collect();

        assert!(crate::lua::globals::reuse_thread(&lua, &thread, &f2));
        assert_eq!(thread.resume::<i64>(4).expect("reused run"), 40);
    }

    /// Dropping `raw::Api` while its VM stays open, as the tests here do, takes the Instance destructor with it (raw.rs `impl
    /// Drop for Api`): the VM frees its Instances (game, workspace) at its close, and their destructor wrote into the freed Api.
    #[test]
    fn dropping_raw_api_with_its_vm_open_takes_the_instance_destructor() {
        let engine = Engine::new(Options::default()).expect("engine");
        let lua = Lua::new();
        crate::lua::start(&lua, &engine).expect("start");
        let game = crate::lua::instance_value(&lua, &engine, engine.world().game).expect("game");
        assert!(crate::lua::instance_id(&game).is_some());
        let destructor = || unsafe { ffi::lua_getuserdatadtor(lua.state(), crate::lua::raw::INSTANCE_TAG) };
        assert!(destructor().is_some());
        engine.lua.borrow_mut().raw = None;
        let detached = destructor().is_none();
        if !detached {
            // (closing the VM would free its Instances into the freed Api: the test fails rather than corrupting the heap)
            std::mem::forget((game, lua));
            panic!("the Instance destructor outlived its Api");
        }
        drop(game);
        lua.gc_collect().expect("collect");
        drop(lua);
    }

    /// When `raw::push_bridged` returns `false`, `push_sent_on_stack` surfaces `StackError` rather than
    /// leaving a table construction one slot short.
    #[test]
    fn push_sent_on_stack_surfaces_push_bridged_failure() {
        let engine = Engine::new(Options::default()).expect("engine");
        let lua = Lua::new();
        crate::lua::start(&lua, &engine).expect("start");
        let f: LuaFunction = lua.load("return function() end").eval().expect("f");
        let sent = Sent::Table(vec![(Key::Index(1), Sent::Value(LuaValue::Function(f)))]);

        // Removing `raw::Api` makes `raw::push_bridged` return `false`.
        engine.lua.borrow_mut().raw = None;
        let state = lua.state();
        let top = unsafe { ffi::lua_gettop(state) };
        let result = unsafe { push_sent_on_stack(state, &lua, &engine, &sent, false) };
        unsafe { ffi::lua_settop(state, top) };
        assert!(matches!(result, Err(LuaError::StackError)), "expected StackError, got {result:?}");
        assert_eq!(unsafe { ffi::lua_gettop(state) }, top);
    }
}

//! A StyleRule's values and transitions and a StyleQuery's conditions: the methods that read and write them, over the blobs
//! that hold them ([`super::codec`]).
//!
//! Measured in a 0.747 playing client and its server (roblox-sim, script identity 2; tools/parity/probes/style_values.luau,
//! style_transitions.luau, style_queries.luau, style_api_edges.luau, twice on each side):
//!
//! - SetProperty(name, value) keeps any name (a number's as its text, `""` too) and any value it can hold, as given: nothing is
//!   cast or checked against the instance it will style (that is the style pass's). nil removes the entry. A value it cannot hold
//!   is dropped with the warning ``Type `Instance` is not supported as a StyleRule property value`` (`` `Array` `` or
//!   `` `Dictionary` `` for a table, `` `Function` ``, `` `DateTime` ``, `` `EventInstance` `` for a signal); a thread, a plain
//!   userdata, an Enum or the Enums reads as nil (the entry goes, no warning); a Content keeps its URI (read back as that
//!   string), and one with no URI (`Content.none`) is dropped with ``Only Content with type Uri is supported as a StyleRule
//!   property value``. A dropped value leaves the entry it names as it was. SetProperties(t) replaces the whole table likewise. GetProperty gives the value (nil for a name it
//!   has not), GetProperties a new table each call.
//! - SetPropertyTransition(name, info) keeps a TweenInfo for any name; nil removes it, and any other value (a number, a table, a
//!   string) is ignored. SetDefaultPropertyTransition and SetPropertyTransition("*", info) keep the one for every property (the
//!   blob's `*` entry), which GetPropertyTransitions lists under `*`. SetPropertyTransitions(t) replaces the whole table, keeping
//!   only the TweenInfos: the default goes unless `t` has a `*`.
//! - A query's conditions are its seven: MinSize, MaxSize, AspectRatioRange, PreferredInput, PreferredTextSize,
//!   ReducedMotionEnabled, ViewportDisplaySize (case as written). SetCondition keeps any value it can hold for one of them (5 and
//!   "x" for MinSize: the query ignores what it cannot compare) and nil removes it; a value it cannot hold is dropped with the
//!   rule's warnings in a query's words (``Type `Instance` is not supported as a StyleQuery condition value``), the condition
//!   keeping what it held. A name not among them is not kept (GetCondition and GetConditions give nothing for it).
//!   SetConditions(t) replaces the table, warning for each value it drops; GetConditions gives a new one.
//!
//! The argument errors are the client's checks of the reflected parameters (lua/arguments.rs): `Argument 1 missing or nil`,
//! `Unable to cast double to Dictionary`, `Unable to cast Array to Dictionary`, `Invalid table key type used`.
//!
//! Not matched (STYLE-VALUE-TYPES): a client keeps a Ray, a Region3, a Vector2int16, a Vector3int16, PhysicalProperties, Faces,
//! Axes, a buffer and a TweenInfo in a rule (and a Ray in a condition) without a warning; their bytes in the blob are not
//! measured, so here they are dropped with the warning above, named by typeof. Not measured: a condition's Content with no URI
//! (here the rule's warning in a query's words).

use std::rc::Rc;

use mlua::prelude::*;

use super::{
    Names,
    codec::{self, DEFAULT_TRANSITION, Held, Table, Transition, Transitions},
};
use crate::{
    ClassId, Engine, InstanceId, NameId, Reflection, State,
    instance as core,
    lua::{
        Args, Flow, convert, none,
        types::{LTweenInfo, tween_info_value},
        typeof_value, values,
    },
    services::{Behaviors, method},
    value::{Str, Value},
};

/// The conditions a StyleQuery keeps (its hidden properties of these names)
const CONDITIONS: [&str; 7] = ["AspectRatioRange", "MaxSize", "MinSize", "PreferredInput", "PreferredTextSize", "ReducedMotionEnabled", "ViewportDisplaySize"];

/// The blob `name` of `id` holds, if any
fn blob(state: &State, id: InstanceId, name: NameId) -> Option<&Str> {
    match state.dom.raw_get(id, name) {
        Some(Value::String(bytes)) => Some(bytes),
        _ => None,
    }
}

/// A rule's values, as its PropertiesSerialize holds them (sorted by name; an entry of a type the engine cannot hold is its bytes)
pub(crate) fn properties(state: &State, reflection: &Reflection, rule: InstanceId) -> Table {
    let Some(names) = state.styles.names else { return Vec::new() };
    blob(state, rule, names.properties).map_or_else(Vec::new, |bytes| codec::decode_table(reflection, bytes.as_bytes()))
}

/// A rule's transitions, as its PropertyTransitionsSerialize holds them (`*` the default)
pub(crate) fn transitions(state: &State, rule: InstanceId) -> Transitions {
    let Some(names) = state.styles.names else { return Vec::new() };
    blob(state, rule, names.transitions).map_or_else(Vec::new, |bytes| codec::decode_transitions(bytes.as_bytes()))
}

/// A query's conditions, as its ConditionsSerialize holds them
pub(crate) fn conditions(state: &State, reflection: &Reflection, query: InstanceId) -> Table {
    let Some(names) = state.styles.names else { return Vec::new() };
    blob(state, query, names.conditions).map_or_else(Vec::new, |bytes| codec::decode_table(reflection, bytes.as_bytes()))
}

/// Stores a blob as the engine stores a value it computed: no Changed (no script reads the property), the property hooks run
/// (replication, a recorder)
fn store(engine: &Engine, id: InstanceId, name: NameId, bytes: Vec<u8>) {
    let hooks = engine.hooks.borrow();
    let mut state = engine.state.borrow_mut();
    core::raw_set_unsignalled(&mut state, &engine.reflection, &hooks, id, name, Value::String(Str::new(&bytes)));
}

fn store_table(engine: &Engine, id: InstanceId, name: NameId, table: &Table) {
    store(engine, id, name, codec::encode_table(&engine.reflection, table));
}

fn store_transitions(engine: &Engine, id: InstanceId, name: NameId, transitions: &Transitions) {
    store(engine, id, name, codec::encode_transitions(transitions));
}

/// Sets entry `name` of a sorted table (None: removes it); whether the table changed
fn put<T>(table: &mut Vec<(Str, T)>, name: &[u8], value: Option<T>) -> bool {
    match (codec::find(table, name), value) {
        (Ok(index), Some(value)) => {
            table[index].1 = value;
            true
        }
        (Err(index), Some(value)) => {
            table.insert(index, (Str::new(name), value));
            true
        }
        (Ok(index), None) => {
            table.remove(index);
            true
        }
        (Err(_), None) => false,
    }
}

/// Why a value is not kept, as the warning says it
enum Refused {
    /// ``Type `<kind>` is not supported as a ...``
    Type(String),
    /// A Content that is no URI (`Content.none`)
    Content,
    /// Read as nil, so it removes the entry, with no warning: a thread, a plain userdata, an Enum, the Enums
    Nil,
}

/// A value as a rule or a condition keeps it, or why not
fn kept(engine: &Engine, value: &LuaValue) -> Result<Value, Refused> {
    match value {
        // (Roblox names a table an Array, as SetAttribute's error does: measured for {}; a table with string keys a Dictionary)
        LuaValue::Table(table) if table.raw_len() > 0 || table.is_empty() => Err(Refused::Type("Array".into())),
        LuaValue::Table(_) => Err(Refused::Type("Dictionary".into())),
        LuaValue::Function(_) => Err(Refused::Type("Function".into())),
        LuaValue::Thread(_) | LuaValue::LightUserData(_) => Err(Refused::Nil),
        _ => {
            let held = convert::from_lua(value);
            if let Value::Content(content) = &held
                && content.uri().is_none()
            {
                return Err(Refused::Content);
            }
            if codec::holds(&held) {
                return Ok(held);
            }
            match typeof_value(engine, value).as_str() {
                "userdata" | "Enum" | "Enums" => Err(Refused::Nil),
                // (a signal is named as the engine's type for it)
                "RBXScriptSignal" => Err(Refused::Type("EventInstance".into())),
                other => Err(Refused::Type(other.into())),
            }
        }
    }
}

/// The warning for a value a rule (`what` "StyleRule property") or a query ("StyleQuery condition") does not keep
fn warn_dropped(engine: &Engine, refused: Refused, what: &str) {
    let text = match refused {
        Refused::Type(kind) => format!("Type `{kind}` is not supported as a {what} value"),
        Refused::Content => format!("Only Content with type Uri is supported as a {what} value"),
        Refused::Nil => return,
    };
    engine.output("warn", text, None);
}

const RULE_VALUE: &str = "StyleRule property";
const CONDITION_VALUE: &str = "StyleQuery condition";

/// A table argument's entries by name, as the methods that take one read them: a name is a string or a number's text (the
/// argument check took no other key)
fn pairs(lua: &Lua, engine: &Engine, value: &LuaValue) -> Result<Vec<(Vec<u8>, LuaValue)>, Flow> {
    let LuaValue::Table(table) = value else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for pair in table.clone().pairs::<LuaValue, LuaValue>() {
        let (key, value) = pair?;
        out.push((convert::cast_text(lua, engine, &key)?, value));
    }
    Ok(out)
}

/// The text of a name argument (lua/arguments.rs made it one)
fn name_arg(args: &Args, at: usize) -> Vec<u8> {
    match args.get(at) {
        LuaValue::String(text) => text.as_bytes().to_vec(),
        _ => Vec::new(),
    }
}

fn table_value(lua: &Lua, engine: &Engine, table: &Table) -> LuaResult<LuaValue> {
    let out = lua.create_table()?;
    for (name, held) in table {
        if let Held::Value(value) = held {
            out.raw_set(lua.create_string(name.as_bytes())?, convert::to_lua(lua, engine, value)?)?;
        }
    }
    Ok(LuaValue::Table(out))
}

fn held_value(lua: &Lua, engine: &Engine, held: Option<&Held>) -> LuaResult<LuaValue> {
    match held {
        Some(Held::Value(value)) => convert::to_lua(lua, engine, value),
        _ => Ok(LuaValue::Nil),
    }
}

/// A script's TweenInfo as a transition keeps it
fn transition_of(engine: &Engine, value: &LuaValue) -> Option<Transition> {
    let LuaValue::UserData(userdata) = value else { return None };
    let info = crate::lua::types::tween_info_of(userdata)?;
    let item = |id| engine.reflection.enum_item_info(id).value as u32;
    Some(Transition {
        time: info.time() as f32,
        delay: info.delay() as f32,
        repeats: info.repeats() as i32,
        style: item(info.easing_style),
        direction: item(info.easing_direction),
        reverses: info.reverses,
    })
}

/// A transition as a script reads it: a new TweenInfo
fn tween_info(lua: &Lua, engine: &Engine, transition: &Transition) -> LuaResult<LuaValue> {
    let reflection = &engine.reflection;
    let item = |enum_name: &str, number: u32| {
        let id = reflection.enum_id(enum_name)?;
        let found = &reflection.enums[id as usize];
        found.by_value.get(&(number as i64)).copied().or_else(|| found.items.first().copied())
    };
    let (Some(easing_style), Some(easing_direction)) = (item("EasingStyle", transition.style), item("EasingDirection", transition.direction)) else {
        return Ok(LuaValue::Nil);
    };
    let info = LTweenInfo {
        time: transition.time as f64,
        easing_style,
        easing_direction,
        repeat_count: transition.repeats as f64,
        reverses: transition.reverses,
        delay_time: transition.delay as f64,
    };
    Ok(LuaValue::UserData(tween_info_value(lua, info)?))
}

pub(super) fn install(engine: &Rc<Engine>, behaviors: &mut Behaviors, names: &Names) {
    let reflection = engine.reflection.clone();
    let names = *names;
    let mut add = |class: ClassId, name: &str, function: crate::services::MethodFn| {
        if let Some(name) = reflection.name_id(name) {
            behaviors.add_method(class, name, function);
            behaviors.check_arguments(class, name);
        }
    };
    let rule = names.rule;

    // Values
    add(rule, "GetProperty", method(|lua, engine, id, args| {
        let table = properties(&engine.state.borrow(), &engine.reflection, id);
        let found = codec::find(&table, &name_arg(args, 1)).ok().map(|index| &table[index].1);
        Ok(values([held_value(lua, engine, found)?]))
    }));
    add(rule, "GetProperties", method(|lua, engine, id, _| {
        let table = properties(&engine.state.borrow(), &engine.reflection, id);
        Ok(values([table_value(lua, engine, &table)?]))
    }));
    add(rule, "SetProperty", method(move |_, engine, id, args| {
        let name = name_arg(args, 1);
        let value = match args.get(2) {
            LuaValue::Nil => None,
            value => match kept(engine, value) {
                Ok(value) => Some(Held::Value(value)),
                Err(Refused::Nil) => None,
                Err(refused) => {
                    warn_dropped(engine, refused, RULE_VALUE);
                    return Ok(none());
                }
            },
        };
        let mut table = properties(&engine.state.borrow(), &engine.reflection, id);
        if put(&mut table, &name, value) {
            store_table(engine, id, names.properties, &table);
        }
        // (the value set again restyles too: measured, tools/parity/probes/style_signals.luau "the same value")
        super::values_set(&mut engine.state.borrow_mut(), id);
        Ok(none())
    }));
    add(rule, "SetProperties", method(move |lua, engine, id, args| {
        let mut table: Table = Vec::new();
        for (name, value) in pairs(lua, engine, args.get(1))? {
            match kept(engine, &value) {
                Ok(value) => {
                    put(&mut table, &name, Some(Held::Value(value)));
                }
                Err(refused) => warn_dropped(engine, refused, RULE_VALUE),
            }
        }
        store_table(engine, id, names.properties, &table);
        super::values_set(&mut engine.state.borrow_mut(), id);
        Ok(none())
    }));

    // Transitions
    add(rule, "GetPropertyTransitions", method(|lua, engine, id, _| {
        // (the default too, under `*`: measured, tools/parity/probes/style_api_edges.luau)
        let out = lua.create_table()?;
        for (name, transition) in transitions(&engine.state.borrow(), id) {
            out.raw_set(lua.create_string(name.as_bytes())?, tween_info(lua, engine, &transition)?)?;
        }
        Ok(values([LuaValue::Table(out)]))
    }));
    add(rule, "GetDefaultPropertyTransition", method(|lua, engine, id, _| {
        let table = transitions(&engine.state.borrow(), id);
        let found = codec::find(&table, DEFAULT_TRANSITION).ok().map(|index| table[index].1);
        Ok(values([match found {
            Some(transition) => tween_info(lua, engine, &transition)?,
            None => LuaValue::Nil,
        }]))
    }));
    // (a value that is no TweenInfo and not nil changes nothing)
    let set_one = move |engine: &Rc<Engine>, id: InstanceId, name: &[u8], value: &LuaValue| {
        let transition = match value {
            LuaValue::Nil => None,
            value => match transition_of(engine, value) {
                Some(transition) => Some(transition),
                None => return,
            },
        };
        let mut table = transitions(&engine.state.borrow(), id);
        if put(&mut table, name, transition) {
            store_transitions(engine, id, names.transitions, &table);
        }
    };
    add(rule, "SetPropertyTransition", method(move |_, engine, id, args| {
        set_one(engine, id, &name_arg(args, 1), args.get(2));
        Ok(none())
    }));
    add(rule, "SetDefaultPropertyTransition", method(move |_, engine, id, args| {
        set_one(engine, id, DEFAULT_TRANSITION, args.get(1));
        Ok(none())
    }));
    add(rule, "SetPropertyTransitions", method(move |lua, engine, id, args| {
        // (the whole table, the default too: a `*` entry sets it, none drops it; measured, style_api_edges.luau)
        let mut table: Transitions = Vec::new();
        for (name, value) in pairs(lua, engine, args.get(1))? {
            if let Some(transition) = transition_of(engine, &value) {
                put(&mut table, &name, Some(transition));
            }
        }
        store_transitions(engine, id, names.transitions, &table);
        Ok(none())
    }));

    // Conditions
    let query = names.query;
    let known = |name: &[u8]| CONDITIONS.iter().any(|condition| condition.as_bytes() == name);
    add(query, "GetCondition", method(move |lua, engine, id, args| {
        let name = name_arg(args, 1);
        if !known(&name) {
            return Ok(values([LuaValue::Nil]));
        }
        let table = conditions(&engine.state.borrow(), &engine.reflection, id);
        let found = codec::find(&table, &name).ok().map(|index| &table[index].1);
        Ok(values([held_value(lua, engine, found)?]))
    }));
    add(query, "GetConditions", method(|lua, engine, id, _| {
        let table = conditions(&engine.state.borrow(), &engine.reflection, id);
        Ok(values([table_value(lua, engine, &table)?]))
    }));
    add(query, "SetCondition", method(move |_, engine, id, args| {
        let name = name_arg(args, 1);
        if !known(&name) {
            return Ok(none());
        }
        let value = match args.get(2) {
            LuaValue::Nil => None,
            value => match kept(engine, value) {
                Ok(value) => Some(Held::Value(value)),
                Err(Refused::Nil) => None,
                Err(refused) => {
                    warn_dropped(engine, refused, CONDITION_VALUE);
                    return Ok(none());
                }
            },
        };
        let mut table = conditions(&engine.state.borrow(), &engine.reflection, id);
        if put(&mut table, &name, value) {
            store_table(engine, id, names.conditions, &table);
        }
        Ok(none())
    }));
    add(query, "SetConditions", method(move |lua, engine, id, args| {
        let mut table: Table = Vec::new();
        for (name, value) in pairs(lua, engine, args.get(1))? {
            if !known(&name) {
                continue;
            }
            match kept(engine, &value) {
                Ok(value) => {
                    put(&mut table, &name, Some(Held::Value(value)));
                }
                Err(refused) => warn_dropped(engine, refused, CONDITION_VALUE),
            }
        }
        store_table(engine, id, names.conditions, &table);
        Ok(none())
    }));
}

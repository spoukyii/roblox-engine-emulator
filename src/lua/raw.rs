//! Instances as raw tagged Luau userdata with C metamethods (the hot path of the script API),
//! and their lifetime.
//!
//! An Instance is a 24-byte userdata with tag [`INSTANCE_TAG`] (payload: slot index, generation,
//! creation serial and a pointer to this engine's [`Api`]); the tag's metatable (`lua_setuserdatametatable`) holds
//! C functions for `__index`, `__newindex`, `__namecall` and `__tostring`. They bypass mlua's
//! callback machinery: keys resolve through Luau string atoms (`useratom` maps a string to its
//! interned `NameId` once per string), members through a per-(class, name) dispatch cache, and
//! the common cases (plain property reads and writes of primitive / enum / instance values,
//! datatype values (a new userdata each read), Name / Parent / ClassName, children by name, events, the frequent
//! Instance methods) run without a Luau or mlua call. Everything else falls back to mlua
//! functions (`instance::get` / `instance::assign`, a behaviour method's protocol function)
//! called from C. Script errors are raised from the C function itself with `luaL_where(L, 1)`
//! (the script line), after every Rust value is dropped, exactly where the old Luau wrappers
//! raised them; method yields are `lua_yield` from the C function (it has a continuation, so the
//! Luau stub methods it calls may yield too).
//!
//! Lifetime: userdata are cached in a weak-valued table by slot, and anchored (a strong table)
//! while their instance is in the DataModel, so identity holds for every instance a script can
//! still reach while unreferenced parentless instances become collectable. A userdata's
//! destructor counts it out; [`collect`] (run from the frame loop) frees a parentless subtree
//! once none of its instances has a userdata, nothing in the engine references it (instance
//! properties, queued events and timers, pins) and it is not the DataModel.

use std::{
    cell::{Cell, RefCell},
    ffi::{c_char, c_int, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
    sync::{Arc, OnceLock},
};

use mlua::{ffi, prelude::*};
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    Flow, instance as linstance,
    instance::{find_first_child, find_first_child_which_is_a, materialize, materialize_named},
};
use crate::{
    ClassId, Engine, InstanceId, K, NameId, Reflection, State,
    dom::flags,
    instance::{self as core, Member as Resolved, WriteGate},
    reflection::ScriptType,
    value::{Str, Value},
};

/// The userdata tag of Instances (mlua uses 1 and its internal destructor tag).
pub const INSTANCE_TAG: c_int = 73;
/// A tag only used to check the Udata header layout at startup.
const PROBE_TAG: c_int = 74;

#[repr(C)]
struct Payload {
    index: u32,
    generation: u32,
    /// The instance's creation serial: what the patched VM hashes an Instance key by (ltable.cpp `hashuserdata`). A slot is
    /// reused when the collector frees an instance, which depends on the heap, so a slot hash orders `pairs` differently per run.
    serial: u32,
    api: *const Api,
}

const PAYLOAD_SIZE: usize = std::mem::size_of::<Payload>();

const REGISTRY: c_int = ffi::LUA_REGISTRYINDEX;

// Udata header (lobject.h): tt, marked, memcat, tag (u8 each), len (int), metatable, data
const TAG_OFFSET: usize = 13;
const LEN_OFFSET: usize = 12;

/// Reads the payload pointer of a raw tagged Luau userdata (matching `tag` and `len`, no Lua call).
///
/// # Safety
/// Caller must ensure `tag` and `len` match the payload type stored at that tag.
#[inline]
pub(crate) unsafe fn tagged_ud_data(ud: &LuaAnyUserData, tag: c_int, len: usize) -> Option<*const c_void> {
    let data = ud.to_pointer() as *const u8;
    if data.is_null() {
        return None;
    }
    unsafe {
        if *data.sub(TAG_OFFSET) as c_int != tag
            || std::ptr::read_unaligned(data.sub(LEN_OFFSET) as *const i32) as usize != len
        {
            return None;
        }
        Some(data as *const c_void)
    }
}

/// Creates a raw tagged userdata on `lua` using `push_fn` without `lua.exec_raw` (zero pcall, zero
/// temporary C-closure allocation, and zero extra `ccalls` count in VM profiling). Falls back to
/// `lua.exec_raw` only if called before `raw::install` registers the bridge table.
///
/// # Safety
/// `push_fn` must push exactly one Luau userdata onto the given `state` stack.
#[inline]
pub(crate) unsafe fn create_tagged_ud(lua: &Lua, push_fn: impl FnOnce(*mut ffi::lua_State)) -> LuaResult<LuaAnyUserData> {
    if let Some(bridge) = super::globals::reuse_bridge(lua) {
        let state = lua.current_thread().state();
        if unsafe { ffi::lua_checkstack(state, 3) } != 0 {
            push_fn(state);
            return match unsafe { bridge.pop(state)? } {
                LuaValue::UserData(ud) => Ok(ud),
                _ => Err(LuaError::runtime("expected tagged userdata")),
            };
        }
    }
    unsafe { lua.exec_raw((), push_fn) }
}

/// The instance behind a userdata (no Lua call: reads the Udata header in front of the payload).
#[inline]
pub fn instance_of_ud(ud: &LuaAnyUserData) -> Option<InstanceId> {
    unsafe {
        let data = tagged_ud_data(ud, INSTANCE_TAG, PAYLOAD_SIZE)?;
        let payload = &*(data as *const Payload);
        Some(InstanceId { index: payload.index, generation: payload.generation })
    }
}

/// The instance a script value is, if any.
#[inline]
pub fn instance_id(value: &LuaValue) -> Option<InstanceId> {
    match value {
        LuaValue::UserData(ud) => instance_of_ud(ud),
        _ => None,
    }
}

// Dispatch

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Read {
    /// A reflected property without a getter: the stored value or the class default
    Plain,
    Name,
    Parent,
    ClassName,
    /// Sound's computed playback reads (world/sound.rs)
    SoundTimePosition,
    SoundIsPlaying,
    SoundIsPaused,
    SoundIsLoaded,
    SoundTimeLength,
    Method,
    Event,
    /// Not a member: a child by name, else an error
    Child,
    /// Getters, callbacks: `instance::get`
    Slow,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Write {
    /// A writable reflected property without a setter (property index)
    Plain(u32),
    /// A Sound or SoundGroup Volume write: held to 0..10 (NaN kept, -0 kept) inline by `linstance::volume_for`, skipping PRE_STORE
    Volume(u32),
    Parent,
    Name,
    Slow,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Base {
    FindFirstChild,
    IsA,
    GetChildren,
    GetDescendants,
    FindFirstChildOfClass,
    FindFirstChildWhichIsA,
    FindFirstAncestor,
    FindFirstAncestorOfClass,
    FindFirstAncestorWhichIsA,
    IsDescendantOf,
    IsAncestorOf,
    GetPropertyChangedSignal,
    GetAttribute,
    SetAttribute,
    GetFullName,
    WaitForChild,
    HasTag,
    /// BindableEvent:Fire (services/mod.rs): fires Event with the arguments
    FireBindable,
    /// Loopback client RemoteEvent:FireServer (loopback/remotes.rs): queues Msg::Event directly
    FireServer,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Call {
    /// An Instance method implemented inline (the base behaviour, not overridden)
    Base(Base),
    /// Any other method: its function (protocol or Luau) called from C
    Function,
    /// Not a method: `instance[key](instance, ...)`
    NotMethod,
}

#[derive(Clone, Copy, Debug)]
struct Member {
    read: Read,
    write: Write,
    call: Call,
    /// Slot in the functions table of the function `instance[key]` returns (0: not yet made)
    index_fn: c_int,
    /// Slot of the function a method call runs (0: not yet made)
    call_fn: c_int,
    /// What a call of it costs Studio (crate::cost), charged to the work clock
    cost: f32,
    /// The name its value is kept under: the key's own, or for a deprecated lower-case property the property it
    /// stands for (`brickColor` -> BrickColor, Engine::member_name)
    name: NameId,
    /// A BasePart's read of where it is or how it moves (CFrame, Position, Orientation, Velocity, RotVelocity,
    /// AssemblyAngularVelocity): a client works the part out again and keeps its motion (world/gravity.rs placed_read)
    placed: bool,
    /// Precomputed write flags and prices for `Write::Plain` and `Write::Name`
    write_plan: linstance::WritePlan,
}

fn base_method(name: NameId) -> Option<Base> {
    const MAP: &[(K, Base)] = &[
        (K::FindFirstChild, Base::FindFirstChild),
        (K::findFirstChild, Base::FindFirstChild),
        (K::IsA, Base::IsA),
        (K::isA, Base::IsA),
        (K::GetChildren, Base::GetChildren),
        (K::children, Base::GetChildren),
        (K::getChildren, Base::GetChildren),
        (K::GetDescendants, Base::GetDescendants),
        (K::FindFirstChildOfClass, Base::FindFirstChildOfClass),
        (K::FindFirstChildWhichIsA, Base::FindFirstChildWhichIsA),
        (K::FindFirstAncestor, Base::FindFirstAncestor),
        (K::FindFirstAncestorOfClass, Base::FindFirstAncestorOfClass),
        (K::FindFirstAncestorWhichIsA, Base::FindFirstAncestorWhichIsA),
        (K::IsDescendantOf, Base::IsDescendantOf),
        (K::isDescendantOf, Base::IsDescendantOf),
        (K::IsAncestorOf, Base::IsAncestorOf),
        (K::GetPropertyChangedSignal, Base::GetPropertyChangedSignal),
        (K::GetAttribute, Base::GetAttribute),
        (K::SetAttribute, Base::SetAttribute),
        (K::GetFullName, Base::GetFullName),
        (K::WaitForChild, Base::WaitForChild),
        (K::HasTag, Base::HasTag),
    ];
    MAP.iter().find(|(k, _)| *k as NameId == name).map(|(_, base)| *base)
}

fn compute_member(engine: &Engine, class: ClassId, key: NameId) -> Member {
    let reflection = &engine.reflection;
    let base_class = reflection.class_id("Instance").expect("Instance class");
    // (a deprecated lower-case property is the property it stands for: its value, setter and Changed)
    let name = engine.member_name(class, key);
    let mut member = Member { read: Read::Slow, write: Write::Slow, call: Call::NotMethod, index_fn: 0, call_fn: 0, cost: crate::cost::method(reflection.name(name)) as f32, name, placed: false, write_plan: linstance::EMPTY_WRITE_PLAN };
    match engine.resolve_member(class, name) {
        Resolved::Property { property, getter, setter, write } => {
            member.placed = crate::world::gravity::placed_member(engine, class, name);
            let behaviors = engine.behaviors.borrow();
            let base_getter = |n: K| {
                name == n as NameId
                    && match (behaviors.find_getter(reflection, class, name), behaviors.find_getter(reflection, base_class, name)) {
                        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                        _ => false,
                    }
            };
            member.read = if !getter {
                if property.is_some() { Read::Plain } else { Read::Slow }
            } else if base_getter(K::Name) {
                Read::Name
            } else if base_getter(K::Parent) {
                Read::Parent
            } else if base_getter(K::ClassName) {
                Read::ClassName
            } else if let Some(fast) = behaviors
                .find_getter(reflection, class, name)
                .and_then(|found| crate::world::sound::fast_read(engine, class, name, found))
            {
                match fast {
                    crate::world::sound::FastRead::TimePosition => Read::SoundTimePosition,
                    crate::world::sound::FastRead::IsPlaying => Read::SoundIsPlaying,
                    crate::world::sound::FastRead::IsPaused => Read::SoundIsPaused,
                    crate::world::sound::FastRead::IsLoaded => Read::SoundIsLoaded,
                    crate::world::sound::FastRead::TimeLength => Read::SoundTimeLength,
                }
            } else {
                Read::Slow
            };
            let base_setter = |n: K| {
                name == n as NameId
                    && match (behaviors.find_setter(reflection, class, name), behaviors.find_setter(reflection, base_class, name)) {
                        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                        _ => false,
                    }
            };
            member.write = if !matches!(write, WriteGate::Open) {
                // (a write its capabilities refuse raises, and one they grant passes a read-only property: lua/instance.rs assign)
                Write::Slow
            } else if setter {
                if base_setter(K::Parent) {
                    Write::Parent
                } else if base_setter(K::Name) {
                    Write::Name
                } else {
                    Write::Slow
                }
            } else {
                match property {
                    Some(index) if !reflection.property(index).read_only => Write::Plain(index),
                    _ => Write::Slow,
                }
            };
            if matches!(member.write, Write::Plain(_) | Write::Name) {
                member.write_plan = linstance::write_plan(engine, class, name);
                if let Write::Plain(index) = member.write
                    && member.write_plan.flags & linstance::write_flags::VOLUME != 0
                {
                    member.write = Write::Volume(index);
                }
            }
        }
        Resolved::Method { implemented } => {
            member.read = Read::Method;
            member.call = Call::Function;
            if implemented {
                let owner = engine.behaviors.borrow().find_method(reflection, class, name).map(|(owner, _)| owner);
                if owner == Some(base_class) {
                    if let Some(base) = base_method(name) {
                        member.call = Call::Base(base);
                    }
                } else if owner.is_some() && owner == reflection.class_id("BindableEvent") && name == K::Fire as NameId {
                    member.call = Call::Base(Base::FireBindable);
                } else if owner.is_some()
                    && owner == reflection.class_id("RemoteEvent")
                    && reflection.name_id("FireServer") == Some(name)
                    && engine.loopback.borrow().as_ref().is_some_and(|ep| ep.side == crate::loopback::Side::Client)
                {
                    member.call = Call::Base(Base::FireServer);
                }
            }
        }
        Resolved::Event => member.read = Read::Event,
        Resolved::Callback => {}
        // (a property the code lacks the capability for: its read and write raise, before any child of its name is looked for)
        Resolved::Refused { .. } => {}
        Resolved::None => member.read = Read::Child,
    }
    member
}

/// Kept GetChildren lists (key `(instance, CHILDREN_KEY)`, version: its child_version), in a Luau table so C can push them.
/// (Datatype property values are no longer kept: each read is a new userdata, as a client's is.)
#[derive(Default)]
struct ValueCache {
    map: FxHashMap<(InstanceId, NameId), (u32, c_int)>,
    free: Vec<c_int>,
    next: c_int,
}

/// The value-cache key of an instance's GetChildren list (version: its child_version).
const CHILDREN_KEY: NameId = NameId::MAX;

impl ValueCache {
    fn slot(&mut self, key: (InstanceId, NameId), version: u32) -> c_int {
        let slot = match self.map.get(&key) {
            Some(&(_, slot)) => slot,
            None => match self.free.pop() {
                Some(slot) => slot,
                None => {
                    self.next += 1;
                    self.next
                }
            },
        };
        self.map.insert(key, (version, slot));
        slot
    }
}

/// Userdata lifetime bookkeeping (touched by the destructor: never allocate Lua memory while
/// this is borrowed).
#[derive(Default)]
struct Gc {
    /// Live userdata per slot index (0 or 1, 2 while a collected one awaits its destructor)
    live: Vec<u32>,
    /// Whether the slot's userdata is in the anchor table
    anchored: Vec<bool>,
    /// Slots whose last userdata was freed since the last collection
    dead: Vec<u32>,
    /// Instances that were unparented since the last collection
    orphans: Vec<InstanceId>,
    /// Per parentless root a collection found held: the instance that held it (`find_garbage`)
    holders: FxHashMap<InstanceId, InstanceId>,
    /// Roots whose tree an instance property or queued work (not a Luau userdata or a pin) kept at the last
    /// collection: nothing signals the day that reference goes, so they are looked at again (`find_garbage`)
    kept: Vec<InstanceId>,
    /// Frames since the last collection
    frames: u32,
}

/// A parent change the anchor table has not seen yet.
#[derive(Clone, Copy)]
struct Moved {
    id: InstanceId,
    /// The DataModel membership of the subtree changed: re-anchor the whole subtree
    subtree: bool,
    unparented: bool,
}

/// Registry references (for C) of the Luau tables and functions the fast path uses.
#[derive(Default, Clone, Copy)]
struct Refs {
    instances: c_int,
    anchors: c_int,
    values: c_int,
    enums: c_int,
    enum_ids: c_int,
    signals: c_int,
    functions: c_int,
    slow_index: c_int,
    slow_newindex: c_int,
    resolve_call: c_int,
    bridge: c_int,
}

const MEMBER_IC_SIZE: usize = 512;
const MEMBER_IC_MASK: usize = MEMBER_IC_SIZE - 1;
const EMPTY_MEMBER: Member = Member {
    read: Read::Child,
    write: Write::Slow,
    call: Call::NotMethod,
    index_fn: 0,
    call_fn: 0,
    cost: 0.0,
    name: 0,
    placed: false,
    write_plan: linstance::EMPTY_WRITE_PLAN,
};

#[inline]
fn member_ic_key(class: ClassId, name: NameId) -> u64 {
    ((u64::from(class) + 1) << 32) | u64::from(name)
}

#[inline]
fn member_ic_slot(class: ClassId, name: NameId) -> usize {
    ((class as usize).wrapping_mul(0x9e37_79b9) ^ (name as usize)) & MEMBER_IC_MASK
}

/// Single-ownership handle to the VM's registry-rooted bridge table (slot 1 transfers values between
/// Rust/mlua and a Luau C stack with zero pcall or closure allocation). Holding an `Rc<BridgeSlot>`
/// keeps the `LuaRegistryKey` alive so `registry_ref` cannot be unreffed or recycled while any holder
/// (`Api` or `globals::ReuseBridge`) still uses it.
pub(crate) struct BridgeSlot {
    table: LuaTable,
    registry_ref: c_int,
    _key: LuaRegistryKey,
}

impl BridgeSlot {
    fn new(lua: &Lua) -> LuaResult<Self> {
        let table = lua.create_table_with_capacity(1, 0)?;
        let key = lua.create_registry_value(table.clone())?;
        let registry_ref = key.id();
        Ok(Self { table, registry_ref, _key: key })
    }

    #[inline]
    pub(crate) fn registry_ref(&self) -> c_int {
        self.registry_ref
    }

    /// Pushes an mlua value onto `state` through the bridge table (zero Luau heap allocations, zero pcall).
    /// Returns `false` (leaving `state`'s stack height unchanged) if the stack cannot hold 3 slots,
    /// storing into the bridge slot fails, or the registry slot does not hold a table.
    ///
    /// # Safety
    /// `state` must be a live thread of the VM that created this [`BridgeSlot`]. Stack capacity for
    /// 3 slots and the registry slot's table type are checked in-code.
    #[must_use]
    pub(crate) unsafe fn push<V: mlua::IntoLua>(&self, state: *mut ffi::lua_State, value: V) -> bool {
        #[cfg(debug_assertions)]
        let top_before = unsafe { ffi::lua_gettop(state) };
        if unsafe { ffi::lua_checkstack(state, 3) } == 0 {
            return false;
        }
        if self.table.raw_set(1, value).is_err() {
            return false;
        }
        unsafe {
            let kind = ffi::lua_rawgeti_(state, REGISTRY, self.registry_ref);
            if kind != ffi::LUA_TTABLE {
                ffi::lua_pop(state, 1);
                let _ = self.table.raw_set(1, LuaValue::Nil);
                return false;
            }
            ffi::lua_rawgeti_(state, -1, 1);
            ffi::lua_pushnil(state);
            ffi::lua_rawseti_(state, -3, 1);
            ffi::lua_remove(state, -2);
            #[cfg(debug_assertions)]
            debug_assert_eq!(ffi::lua_gettop(state), top_before + 1, "BridgeSlot::push must grow stack by 1");
        }
        true
    }

    /// Pops the top value from `state` as an mlua value through the bridge table (zero pcall).
    ///
    /// # Safety
    /// `state` must be a live thread of the VM that created this [`BridgeSlot`] with at least 1 value
    /// on the stack. Stack capacity for 1 free slot and the registry slot's table type are checked in-code.
    pub(crate) unsafe fn pop(&self, state: *mut ffi::lua_State) -> LuaResult<LuaValue> {
        #[cfg(debug_assertions)]
        let top_before = unsafe { ffi::lua_gettop(state) };
        #[cfg(debug_assertions)]
        debug_assert!(top_before >= 1, "BridgeSlot::pop requires at least 1 value on the stack");
        if unsafe { ffi::lua_checkstack(state, 1) } == 0 {
            return Err(LuaError::StackError);
        }
        unsafe {
            let kind = ffi::lua_rawgeti_(state, REGISTRY, self.registry_ref);
            if kind != ffi::LUA_TTABLE {
                ffi::lua_pop(state, 1);
                return Err(LuaError::runtime("BridgeSlot registry ref does not hold a table"));
            }
            ffi::lua_insert(state, -2);
            ffi::lua_rawseti_(state, -2, 1);
            ffi::lua_pop(state, 1);
            #[cfg(debug_assertions)]
            debug_assert_eq!(ffi::lua_gettop(state), top_before - 1, "BridgeSlot::pop must shrink stack by 1");
        }
        let value = self.table.raw_get(1);
        let _ = self.table.raw_set(1, LuaValue::Nil);
        value
    }
}

/// Per-engine state of the raw Instance API (one per Lua state; payloads point at it).
pub struct Api {
    engine: *const Engine,
    lua: mlua::WeakLua,
    /// The VM's main thread, for [`Api`]'s drop (used only while `lua` upgrades)
    main: *mut ffi::lua_State,
    /// Whether `useratom` maps strings to this reflection's NameIds
    atoms: bool,
    refs: Refs,
    instances: LuaTable,
    values_table: LuaTable,
    enums: LuaTable,
    enum_ids: LuaTable,
    signals: LuaTable,
    functions: LuaTable,
    /// Shared registry-rooted bridge table (slot 1) owned alongside `globals::ReuseBridge`
    bridge: Rc<BridgeSlot>,
    create: RefCell<Option<LuaFunction>>,
    /// Direct-mapped inline cache in front of `members` (avoids RefCell borrow + hash lookup on hits).
    member_ic: Box<[Cell<(u64, Member)>]>,
    members: RefCell<FxHashMap<(ClassId, NameId), Member>>,
    values: RefCell<ValueCache>,
    next_function: Cell<c_int>,
    gc: RefCell<Gc>,
    moved: Rc<RefCell<Vec<Moved>>>,
    /// The scheduler's work clock charges (Scheduler.work)
    work: Rc<Cell<f64>>,
    /// While above 0 the engine's own Luau prices itself and the charges are dropped (Scheduler.muted)
    muted: Rc<Cell<u32>>,
    touched: Rc<RefCell<crate::cost::Touched>>,
    _keys: Vec<LuaRegistryKey>,
}

/// Every Instance userdata reaches its Api through a raw pointer ([`Payload`]`::api`), and the VM runs [`instance_dtor`] on each
/// one it frees, so the destructor goes with the Api. An Emulator closes its VM before the engine's teardown drops the Api, but
/// a VM that outlives it (lua/bindable.rs's tests drop `raw` with their VM open) would otherwise free its Instances into the
/// freed Api: each wrote a borrow flag and a count there, over memory the heap had since handed to another thread (a test
/// binary's heap corruption and access violations, 2026-12-03). The destructor is the VM's, so a VM has one Api ([`install`]
/// runs once per VM). An Api dropped while its VM closes cannot tell (the VM no longer upgrades); none is, because the VM's app
/// data holds its engine until after `lua_close`.
impl Drop for Api {
    fn drop(&mut self) {
        if self.lua.try_upgrade().is_some() {
            // SAFETY: the VM upgrades, so it has not begun to close and `main` is its main thread. A tag's destructor is a field
            // of the VM's global state. No mlua call: one locks, and an Api dropped inside a collection step would panic there.
            unsafe { ffi::lua_setuserdatadtor(self.main, INSTANCE_TAG, None) };
        }
    }
}

impl Api {
    #[inline]
    fn engine(&self) -> &Engine {
        unsafe { &*self.engine }
    }

    #[inline]
    pub(crate) fn engine_ref(&self) -> &Engine {
        self.engine()
    }

    /// Pushes an mlua value onto `state` through the bridge table (zero Luau heap allocations, zero pcall).
    ///
    /// # Safety
    /// `state` must be a live thread of this API's VM. Stack capacity for 3 slots is checked in-code.
    #[must_use]
    pub(crate) unsafe fn push_bridged<V: mlua::IntoLua>(&self, state: *mut ffi::lua_State, value: V) -> bool {
        // SAFETY: caller guarantees `state` belongs to this API's VM; `self.bridge` owns its registry key.
        unsafe { self.bridge.push(state, value) }
    }

    /// Pops the top value from `state` as an mlua value through the bridge table (zero pcall).
    ///
    /// # Safety
    /// `state` must be a live thread of this API's VM with at least 1 value on the stack. Stack capacity
    /// for 1 free slot is checked in-code.
    pub(crate) unsafe fn pop_bridged(&self, state: *mut ffi::lua_State) -> LuaResult<LuaValue> {
        // SAFETY: caller guarantees `state` belongs to this API's VM and has at least 1 value on the stack.
        unsafe { self.bridge.pop(state) }
    }

    /// Charges script work to the work clock (crate::cost).
    #[inline]
    fn charge(&self, seconds: f64) {
        if self.muted.get() == 0 {
            crate::cost::tally_charge(seconds);
            crate::boundary::charged(seconds);
            self.work.set(self.work.get() + seconds);
        }
    }

    /// A crossing for the boundary profiler (src/boundary.rs): nothing unless profiling, and nothing inside the engine's own
    /// Luau pricing a whole call (muted); `name` None, or `child`, is a child looked up by name.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn cross(&self, kind: crate::boundary::Kind, class: ClassId, name: Option<NameId>, child: bool, id: InstanceId, cost: f64, changed: bool) {
        if crate::boundary::active() && self.muted.get() == 0 {
            let engine = self.engine();
            let reflection = &engine.reflection;
            // (a read's stamp: its instance's version, which a change of its own properties by a script or the engine bumps, so the next
            // read is a new value; Parent's value is the parent, which a reparent (Destroy's too) changes without touching the
            // instance's own properties; a child looked up by name reads the child list, whose own version a child added or removed
            // bumps, and the children's names, which any rename changes)
            let version = (kind == crate::boundary::Kind::Get)
                .then(|| {
                    engine.state.try_borrow().ok().and_then(|state| {
                        state.dom.get(id).map(|instance| match name {
                            Some(member) if !child && member == K::Parent as NameId => instance.version ^ instance.parent.map_or(u32::MAX, |parent| parent.index).rotate_left(16),
                            Some(_) if !child => instance.version,
                            _ => instance.child_version ^ state.dom.name_version.rotate_left(16),
                        })
                    })
                })
                .flatten();
            crate::boundary::record(kind, class, name.unwrap_or(crate::boundary::NO_MEMBER), id.index, version, cost, changed, || {
                let owner = name.map_or(class, |name| reflection.declaring_class(class, name));
                (reflection.class(owner).name.to_string(), name.map_or_else(|| "[child]".to_string(), |name| reflection.name(name).to_string()))
            });
        }
    }

    #[inline]
    fn member(&self, class: ClassId, name: NameId) -> Member {
        let key = member_ic_key(class, name);
        let slot = &self.member_ic[member_ic_slot(class, name)];
        let (cached_key, cached_member) = slot.get();
        if cached_key == key {
            crate::profiler::caches::hit(crate::profiler::caches::Cache::Members);
            return cached_member;
        }
        self.member_slow(class, name, key, slot)
    }

    #[inline(never)]
    fn member_slow(&self, class: ClassId, name: NameId, key: u64, slot: &Cell<(u64, Member)>) -> Member {
        if let Some(&member) = self.members.borrow().get(&(class, name)) {
            crate::profiler::caches::hit(crate::profiler::caches::Cache::Members);
            slot.set((key, member));
            return member;
        }
        crate::profiler::caches::miss(crate::profiler::caches::Cache::Members);
        let member = compute_member(self.engine(), class, name);
        self.members.borrow_mut().insert((class, name), member);
        slot.set((key, member));
        member
    }

    fn set_member(&self, class: ClassId, name: NameId, member: Member) {
        self.members.borrow_mut().insert((class, name), member);
        self.member_ic[member_ic_slot(class, name)].set((member_ic_key(class, name), member));
    }

    fn next_function_slot(&self) -> c_int {
        let slot = self.next_function.get() + 1;
        self.next_function.set(slot);
        slot
    }

    fn note_created(&self, index: u32) {
        let mut gc = self.gc.borrow_mut();
        let index = index as usize;
        if gc.live.len() <= index {
            gc.live.resize(index + 1, 0);
            gc.anchored.resize(index + 1, false);
        }
        gc.live[index] += 1;
    }

    fn value_slot(&self, key: (InstanceId, NameId), version: u32) -> c_int {
        self.values.borrow_mut().slot(key, version)
    }

    pub fn clear_members(&self) {
        let mut members = self.members.borrow_mut();
        crate::profiler::caches::evicted(crate::profiler::caches::Cache::Members, members.len() as u64);
        members.clear();
        for slot in &*self.member_ic {
            slot.set((0, EMPTY_MEMBER));
        }
    }
}

static ATOM_REFLECTION: OnceLock<Arc<Reflection>> = OnceLock::new();

/// `useratom`: a string's atom is its member NameId (-1: not a member name, -2: look it up). The VM asks once per new string,
/// and the answer is a lookup by its bytes: the member atoms cache's miss (a later read off the string is its hit).
unsafe extern "C-unwind" fn user_atom(_state: *mut ffi::lua_State, s: *const c_char, len: usize) -> i16 {
    let Some(reflection) = ATOM_REFLECTION.get() else { return -2 };
    crate::profiler::caches::miss(crate::profiler::caches::Cache::Atoms);
    let bytes = unsafe { std::slice::from_raw_parts(s as *const u8, len) };
    match reflection.name_id_bytes(bytes) {
        Some(id) if id < i16::MAX as NameId => id as i16,
        Some(_) => -2,
        None => -1,
    }
}

/// The name id of an atom-carrying string.
#[inline]
unsafe fn name_of(api: &Api, s: *const c_char, atom: c_int) -> Option<NameId> {
    if api.atoms && atom >= 0 {
        crate::profiler::caches::hit(crate::profiler::caches::Cache::Atoms);
        return Some(atom as NameId);
    }
    if api.atoms && atom == -1 {
        crate::profiler::caches::hit(crate::profiler::caches::Cache::Atoms);
        return None;
    }
    crate::profiler::caches::miss(crate::profiler::caches::Cache::Atoms);
    let bytes = unsafe { std::ffi::CStr::from_ptr(s) }.to_bytes();
    api.engine().reflection.name_id_bytes(bytes)
}

/// The engine's raw API.
pub fn api(engine: &Engine) -> Option<Rc<Api>> {
    engine.lua.borrow().raw.clone()
}

/// Pushes an mlua value onto `state` through the engine's raw bridge table (zero pcall).
///
/// # Safety
/// `state` must be a live thread of `engine`'s VM. Stack capacity for 3 slots is checked in-code.
#[must_use]
pub(crate) unsafe fn push_bridged<V: mlua::IntoLua>(state: *mut ffi::lua_State, engine: &Engine, value: V) -> bool {
    let refs = engine.lua.borrow();
    let Some(api) = refs.raw.as_deref() else { return false };
    // SAFETY: caller's contract
    unsafe { api.push_bridged(state, value) }
}

/// Pops the top value from `state` as an mlua value through the engine's raw bridge table (zero pcall).
///
/// # Safety
/// `state` must be a live thread of `engine`'s VM with at least 1 value on the stack. Stack capacity
/// for 1 free slot is checked in-code.
pub(crate) unsafe fn pop_bridged(state: *mut ffi::lua_State, engine: &Engine) -> Option<LuaResult<LuaValue>> {
    let refs = engine.lua.borrow();
    let api = refs.raw.as_deref()?;
    // SAFETY: caller's contract
    Some(unsafe { api.pop_bridged(state) })
}

/// Whether the instance has a live Luau userdata (and whether that userdata is anchored) (diagnostics:
/// `lua::holders`).
pub fn userdata_state(engine: &Engine, id: InstanceId) -> (bool, bool) {
    let Some(api) = api(engine) else { return (false, false) };
    let gc = api.gc.borrow();
    let index = id.index as usize;
    (gc.live.get(index).is_some_and(|&n| n > 0), gc.anchored.get(index).copied().unwrap_or(false))
}

/// Queues every tree outside the DataModel for the next collection and forgets the remembered holders, so each is
/// looked at again (diagnostics: `lua::holders`; a tree is otherwise looked at only when one of its userdata dies or
/// it leaves the DataModel). Returns the trees queued.
pub fn requeue_orphans(engine: &Engine) -> usize {
    let Some(api) = api(engine) else { return 0 };
    let state = engine.state.borrow();
    let mut gc = api.gc.borrow_mut();
    let game = state.collection.game;
    let mut queued = 0;
    for index in 0..state.dom.slot_count() as u32 {
        let Some(id) = state.dom.id_at_slot(index) else { continue };
        if state.dom.at(id).parent.is_none() && Some(id) != game {
            gc.orphans.push(id);
            queued += 1;
        }
    }
    gc.holders.clear();
    queued
}

/// The registry slots of the Instance API's tables, by name (diagnostics: `lua::holders`).
pub fn registry_names(engine: &Engine) -> Vec<(c_int, &'static str)> {
    let Some(api) = api(engine) else { return Vec::new() };
    let refs = &api.refs;
    vec![
        (refs.instances, "ree instance userdata cache"),
        (refs.anchors, "ree anchors of instances in the DataModel"),
        (refs.values, "ree children list cache"),
        (refs.enums, "ree enums"),
        (refs.enum_ids, "ree enum ids"),
        (refs.signals, "ree signal objects"),
        (refs.functions, "ree member functions"),
        (refs.slow_index, "ree slow index"),
        (refs.slow_newindex, "ree slow newindex"),
        (refs.resolve_call, "ree resolve call"),
        (refs.bridge, "ree bridge"),
    ]
}

fn registry_table(lua: &Lua, keys: &mut Vec<LuaRegistryKey>, mode: Option<&str>) -> LuaResult<(LuaTable, c_int)> {
    let table = lua.create_table()?;
    if let Some(mode) = mode {
        let meta = lua.create_table()?;
        meta.raw_set("__mode", mode)?;
        table.set_metatable(Some(meta))?;
    }
    let key = lua.create_registry_value(table.clone())?;
    let id = key.id();
    keys.push(key);
    Ok((table, id))
}

fn registry_function(lua: &Lua, keys: &mut Vec<LuaRegistryKey>, function: LuaFunction) -> LuaResult<c_int> {
    let key = lua.create_registry_value(function)?;
    let id = key.id();
    keys.push(key);
    Ok(id)
}

/// Creates the raw API's tables, fallback functions and bookkeeping (Engine.Start, before any
/// enum item, signal or instance reaches Luau). The metatable is installed by [`set_metatable`].
pub fn install(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<()> {
    // (a first touch is priced by the instance's class: cost.rs COLD_TOUCH_GUI)
    engine.state.borrow().sched.touched.borrow_mut().set_prices(&engine.reflection);
    let mut keys = Vec::new();
    let (instances, instances_ref) = registry_table(lua, &mut keys, Some("v"))?;
    let (_anchors, anchors_ref) = registry_table(lua, &mut keys, None)?;
    let (values_table, values_ref) = registry_table(lua, &mut keys, None)?;
    let (enums, enums_ref) = registry_table(lua, &mut keys, None)?;
    let (enum_ids, enum_ids_ref) = registry_table(lua, &mut keys, None)?;
    let (signals, signals_ref) = registry_table(lua, &mut keys, None)?;
    let (functions, functions_ref) = registry_table(lua, &mut keys, None)?;
    let bridge = Rc::new(BridgeSlot::new(lua)?);
    let bridge_ref = bridge.registry_ref();
    super::globals::install_reuse_bridge(lua, bridge.clone());

    // Fallbacks (mlua functions called from C): (value, message, level) / (message, level)
    let e = engine.clone();
    let slow_index = lua.create_function(move |lua, (this, key): (LuaValue, LuaValue)| {
        let Some(id) = instance_id(&this) else { return Err(LuaError::runtime("invalid Instance")) };
        match linstance::get(lua, &e, id, &key) {
            Ok(value) => Ok((value, LuaValue::Nil, 0)),
            Err(Flow::Error(error)) => Ok((LuaValue::Nil, LuaValue::String(lua.create_string(&error.message)?), error.level as i64)),
            Err(Flow::Fail(error)) => Err(error),
            Err(Flow::Yield) => Err(LuaError::runtime("attempt to yield across metamethod/C-call boundary")),
            Err(Flow::Raised(value)) => Ok((LuaValue::Nil, LuaValue::String(lua.create_string(Flow::raised_text(&value))?), 0)),
        }
    })?;
    let e = engine.clone();
    let slow_newindex = lua.create_function(move |lua, (this, key, value): (LuaValue, LuaValue, LuaValue)| {
        let Some(id) = instance_id(&this) else { return Err(LuaError::runtime("invalid Instance")) };
        match linstance::assign(lua, &e, id, &key, &value) {
            Ok(()) => Ok((LuaValue::Nil, 0)),
            Err(Flow::Error(error)) => Ok((LuaValue::String(lua.create_string(&error.message)?), error.level as i64)),
            Err(Flow::Fail(error)) => Err(error),
            Err(Flow::Yield) => Err(LuaError::runtime("attempt to yield across metamethod/C-call boundary")),
            Err(Flow::Raised(value)) => Ok((LuaValue::String(lua.create_string(Flow::raised_text(&value))?), 0)),
        }
    })?;
    let e = engine.clone();
    let resolve_call = lua.create_function(move |lua, (this, key): (LuaValue, LuaString)| {
        let Some(id) = instance_id(&this) else { return Err(LuaError::runtime("invalid Instance")) };
        let Some(name) = e.reflection.name_id_bytes(&key.as_bytes()) else { return Ok(LuaValue::Nil) };
        let class = e.state.borrow().dom.at(id).class;
        let function = linstance::call_function(lua, &e, class, name)?;
        if let (Some(function), Some(api)) = (&function, api(&e)) {
            let slot = api.next_function_slot();
            api.functions.raw_set(slot, function.clone())?;
            let mut member = api.member(class, name);
            member.call_fn = slot;
            api.set_member(class, name, member);
        }
        Ok(function.map_or(LuaValue::Nil, LuaValue::Function))
    })?;
    let refs = Refs {
        instances: instances_ref,
        anchors: anchors_ref,
        values: values_ref,
        enums: enums_ref,
        enum_ids: enum_ids_ref,
        signals: signals_ref,
        functions: functions_ref,
        slow_index: registry_function(lua, &mut keys, slow_index)?,
        slow_newindex: registry_function(lua, &mut keys, slow_newindex)?,
        resolve_call: registry_function(lua, &mut keys, resolve_call)?,
        bridge: bridge_ref,
    };

    let atoms = Arc::ptr_eq(ATOM_REFLECTION.get_or_init(|| engine.reflection.clone()), &engine.reflection);
    let moved: Rc<RefCell<Vec<Moved>>> = Rc::default();
    // SAFETY: `lua` is open; its main thread lives as long as it does
    let main = unsafe { ffi::lua_mainthread(lua.state()) };
    let api = Rc::new(Api {
        engine: Rc::as_ptr(engine),
        lua: lua.weak(),
        main,
        atoms,
        refs,
        instances,
        values_table,
        enums,
        enum_ids,
        signals,
        functions,
        bridge,
        create: RefCell::new(None),
        member_ic: vec![Cell::new((0u64, EMPTY_MEMBER)); MEMBER_IC_SIZE].into_boxed_slice(),
        members: RefCell::default(),
        values: RefCell::default(),
        next_function: Cell::new(0),
        gc: RefCell::default(),
        moved: moved.clone(),
        work: engine.state.borrow().sched.work.clone(),
        muted: engine.state.borrow().sched.muted.clone(),
        touched: engine.state.borrow().sched.touched.clone(),
        _keys: keys,
    });

    // The userdata factory for Rust callers (instance_value), with the Api as upvalue
    let api_ptr = Rc::as_ptr(&api) as *mut c_void;
    let create: LuaFunction = unsafe {
        lua.exec_raw((), |state| {
            if atoms {
                (*ffi::lua_callbacks(state)).useratom = Some(user_atom);
            }
            ffi::lua_setuserdatadtor(state, INSTANCE_TAG, Some(instance_dtor));
            let counters = crate::cost::lua_workcounters(state);
            {
                let mut engine_state = engine.state.borrow_mut();
                engine_state.sched.vm_counters = Some(counters);
                crate::luau_profile::set_work_source(
                    engine_state.sched.work.clone(),
                    engine_state.sched.work_drained.clone(),
                    counters,
                );
            }
            ffi::lua_pushlightuserdata(state, api_ptr);
            ffi::lua_pushcclosurek(state, create_instance, c"Instance".as_ptr(), 1, None);
        })?
    };
    *api.create.borrow_mut() = Some(create);
    engine.lua.borrow_mut().raw = Some(api);
    // (the collector steps by the scripts' work, not by the host's speed: at the same points in every run;
    // `--native` turns work counters off and lets the collector keep the wall clock)
    if engine.options.native {
        crate::cost::set_work_counting(lua, false);
    } else {
        let counters = engine.state.borrow().sched.vm_counters;
        if let Some(counters) = counters {
            crate::cost::install_gc_clock(lua, counters)?;
        }
        crate::scheduler::start_cold_tracking(lua, engine);
    }
    // (the engine's own C functions, mlua's callback among them: the objects they make for a script are priced with their operation)
    crate::cost::mark_host_functions(
        lua,
        &[
            meta_index,
            meta_newindex,
            meta_namecall,
            meta_tostring,
            create_instance,
            instance_new,
            table_namecall,
            typeof_c,
            super::vector_methods::vector_namecall,
            super::shared_table::update_c,
            super::shared_table::increment_c,
            super::shared_table::iter_c,
            super::shared_table::iter_step_c,
            super::shared_table::eq_c,
            super::shared_table::tostring_c,
            super::types::random_namecall_c,
            super::types::random_eq_c,
            super::types::random_tostring_c,
            super::types::datetime_namecall_c,
            super::types::datetime_eq_c,
            super::types::datetime_tostring_c,
            super::types::tween_info_eq_c,
            super::types::connection_namecall_c,
            super::types::connection_tostring_c,
            lune_roblox::datatypes::script_error::datatype_namecall,
        ],
    )?;

    // Parent changes that move a subtree into or out of the DataModel re-anchor its userdata
    engine.hooks.borrow_mut().hierarchy_changed.push(Box::new(move |state, id, old, new| {
        let game = state.collection.game;
        let was = old.is_some_and(|parent| rooted(state, parent, game));
        let now = new.is_some_and(|parent| rooted(state, parent, game));
        if was != now || new.is_none() {
            moved.borrow_mut().push(Moved { id, subtree: was != now, unparented: new.is_none() });
        }
    }));
    Ok(())
}

/// Installs the Instance metatable (`__type`, `__metatable`, `__iter` set by the caller) with the
/// C metamethods, after checking the Udata header layout `instance_of_ud` reads.
pub fn set_metatable(lua: &Lua, metatable: LuaTable) -> LuaResult<()> {
    let key = lua.create_registry_value(metatable)?;
    let id = key.id();
    let layout_ok: bool = unsafe {
        lua.exec_raw((), |state| {
            let probe = ffi::lua_newuserdatatagged(state, PAYLOAD_SIZE, PROBE_TAG) as *const u8;
            let ok = *probe.sub(TAG_OFFSET) as c_int == PROBE_TAG
                && std::ptr::read_unaligned(probe.sub(LEN_OFFSET) as *const i32) as usize == PAYLOAD_SIZE
                && ffi::lua_userdatatag(state, -1) == PROBE_TAG;
            ffi::lua_pop(state, 1);
            ffi::lua_rawgeti_(state, REGISTRY, id);
            ffi::lua_pushcclosurek(state, meta_index, c"__index".as_ptr(), 0, None);
            ffi::lua_setfield(state, -2, c"__index".as_ptr());
            ffi::lua_pushcclosurek(state, meta_newindex, c"__newindex".as_ptr(), 0, None);
            ffi::lua_setfield(state, -2, c"__newindex".as_ptr());
            ffi::lua_pushcclosurek(state, meta_namecall, c"__namecall".as_ptr(), 0, Some(namecall_continue));
            ffi::lua_setfield(state, -2, c"__namecall".as_ptr());
            ffi::lua_pushcclosurek(state, meta_tostring, c"__tostring".as_ptr(), 0, None);
            ffi::lua_setfield(state, -2, c"__tostring".as_ptr());
            ffi::lua_setuserdatametatable(state, INSTANCE_TAG);
            ffi::lua_pushboolean(state, ok as c_int);
        })?
    };
    lua.remove_registry_value(key)?;
    if !layout_ok {
        return Err(LuaError::runtime("engine: unexpected Luau Udata layout (lua/raw.rs)"));
    }
    Ok(())
}

// Rust-side conversions

/// The userdata of an instance (cached; created on first use).
/// The engine's main VM, while it runs (for engine code that calls the engine's Luau from where no Lua is at hand)
pub(crate) fn engine_lua(engine: &Engine) -> Option<Lua> {
    let api = engine.lua.borrow().raw.clone()?;
    api.lua.try_upgrade()
}

pub fn instance_value(lua: &Lua, engine: &Engine, id: InstanceId) -> LuaResult<LuaValue> {
    let _ = lua;
    let api = api(engine).expect("raw Instance API not installed");
    if let LuaValue::UserData(ud) = api.instances.raw_get::<LuaValue>(id.index as i64 + 1)? {
        if instance_of_ud(&ud) == Some(id) {
            crate::profiler::caches::hit(crate::profiler::caches::Cache::Wrappers);
            return Ok(LuaValue::UserData(ud));
        }
    }
    crate::profiler::caches::miss(crate::profiler::caches::Cache::Wrappers);
    // (a freed instance never gets a userdata: every use of one would be an engine error)
    if engine.state.try_borrow().is_ok_and(|state| state.dom.get(id).is_none()) {
        return Err(LuaError::runtime("engine error: the instance was freed"));
    }
    crate::profiler::caches::instance_touched(id.index, id.generation);
    let create = api.create.borrow().clone().expect("instance factory");
    create.call::<LuaValue>((id.index, id.generation))
}

/// Builds a 1-based Luau array of Instance userdata directly via the C API (one `engine.state`
/// borrow, direct userdata cache lookup, zero per-element mlua/closure overhead).
pub(crate) fn create_instance_table(lua: &Lua, engine: &Engine, ids: &[InstanceId]) -> LuaResult<LuaTable> {
    let dom_state = engine.state.borrow();
    create_instance_table_with_state(lua, engine, &dom_state, ids)
}

/// [`create_instance_table`] when the caller already holds `&State`.
pub(crate) fn create_instance_table_with_state(lua: &Lua, engine: &Engine, dom_state: &State, ids: &[InstanceId]) -> LuaResult<LuaTable> {
    let table = lua.create_table_with_capacity(ids.len(), 0)?;
    if ids.is_empty() {
        return Ok(table);
    }
    if let Some(api) = api(engine) {
        let state = lua.state();
        // SAFETY: `state` is the live Luau VM owning `api`; we check stack space for the table,
        // instance cache, and `push_instance_with`'s slots (which never allocates a closure or pcalls).
        unsafe {
            if ffi::lua_checkstack(state, 8) != 0 && api.bridge.push(state, &table) {
                let table_idx = ffi::lua_gettop(state);
                ffi::lua_rawgeti_(state, REGISTRY, api.refs.instances);
                let cache = ffi::lua_gettop(state);
                for (index, &child) in ids.iter().enumerate() {
                    push_instance_with(state, &api, Some(dom_state), child, cache);
                    ffi::lua_rawseti_(state, table_idx, index as c_int + 1);
                }
                ffi::lua_pop(state, 2);
                return Ok(table);
            }
        }
    }
    for &id in ids {
        table.raw_push(instance_value(lua, engine, id)?)?;
    }
    Ok(table)
}

/// The userdata of an enum item (nil: none yet); `None` without the raw API.
pub fn enum_item_userdata(engine: &Engine, item: u32) -> LuaResult<Option<LuaValue>> {
    match api(engine) {
        Some(api) => Ok(Some(api.enums.raw_get(item as i64 + 1)?)),
        None => Ok(None),
    }
}

/// Mirrors an enum item's userdata into the tables C reads.
pub fn remember_enum_item(engine: &Engine, item: u32, value: &LuaAnyUserData) -> LuaResult<()> {
    if let Some(api) = api(engine) {
        api.enums.raw_set(item as i64 + 1, value.clone())?;
        api.enum_ids.raw_set(value.clone(), item)?;
    }
    Ok(())
}

/// Returns the `(enums_table, enum_ids_table)` Luau tables from the raw API for direct C enum lookups.
pub(crate) fn enum_item_tables(engine: &Engine) -> Option<(LuaTable, LuaTable)> {
    let api = api(engine)?;
    Some((api.enums.clone(), api.enum_ids.clone()))
}

/// Mirrors a signal's userdata into the table C reads.
/// The userdata of a signal (nil: none yet); `None` without the raw API.
pub fn signal_userdata(engine: &Engine, signal: u32) -> LuaResult<Option<LuaValue>> {
    match api(engine) {
        Some(api) => Ok(Some(api.signals.raw_get(signal as i64 + 1)?)),
        None => Ok(None),
    }
}

pub fn remember_signal(engine: &Engine, signal: u32, value: &LuaAnyUserData) -> LuaResult<()> {
    if let Some(api) = api(engine) {
        api.signals.raw_set(signal as i64 + 1, value.clone())?;
    }
    Ok(())
}

/// Records the function `instance[key]` returns for a method (so C returns it directly).
pub fn remember_index_function(engine: &Engine, class: ClassId, name: NameId, function: &LuaFunction) -> LuaResult<()> {
    let Some(api) = api(engine) else { return Ok(()) };
    let mut member = api.member(class, name);
    if member.index_fn != 0 {
        return Ok(());
    }
    let slot = api.next_function_slot();
    api.functions.raw_set(slot, function.clone())?;
    member.index_fn = slot;
    api.set_member(class, name, member);
    Ok(())
}

// C helpers

enum Out {
    /// Return this many values from the C function
    Ret(c_int),
    /// Raise a script error (level 1: prefixed with the calling line's position)
    Raise(String, u8),
    /// Take the mlua fallback
    Slow,
    /// (namecall) call the member's function
    General,
    /// (namecall) `instance[key](instance, ...)`
    NotMethod,
}

#[inline]
fn guard(body: impl FnOnce() -> Out) -> Out {
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(out) => out,
        Err(panic) if super::refs::is_exhaustion(&*panic) => Out::Raise(super::refs::message(), 0),
        Err(panic) => {
            let message = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".into());
            Out::Raise(format!("engine error: {message}"), 0)
        }
    }
}

/// Raises a string error, charged what a client spends on it (lua/cfunction.rs charge_raised). Every Rust value of the caller
/// must be dropped already (the message is dropped here before `lua_error` unwinds).
unsafe fn raise(state: *mut ffi::lua_State, message: String, level: u8) -> ! {
    unsafe {
        super::cfunction::charge_raised(state, level > 0);
        if level > 0 {
            ffi::luaL_where(state, 1);
        }
        ffi::lua_pushlstring_(state, message.as_ptr() as *const c_char, message.len());
        drop(message);
        if level > 0 {
            ffi::lua_concat(state, 2);
        }
        ffi::lua_error(state)
    }
}

/// Raises the message on top of the stack (with the calling line's position unless level is 0), charged what a client spends
/// on it (lua/cfunction.rs charge_raised).
pub(crate) unsafe fn raise_top(state: *mut ffi::lua_State, level: c_int) -> ! {
    unsafe {
        super::cfunction::charge_raised(state, level != 0);
        if level != 0 {
            ffi::luaL_where(state, 1);
            ffi::lua_insert(state, -2);
            ffi::lua_concat(state, 2);
        }
        ffi::lua_error(state)
    }
}

#[inline]
unsafe fn this<'a>(state: *mut ffi::lua_State) -> Option<(&'a Api, InstanceId)> {
    unsafe {
        let payload = ffi::lua_touserdatatagged(state, 1, INSTANCE_TAG) as *const Payload;
        if payload.is_null() {
            return None;
        }
        let payload = &*payload;
        Some((&*payload.api, InstanceId { index: payload.index, generation: payload.generation }))
    }
}

/// Whether the stack value at `index` is an instance of `class` or of one of its subclasses: a method's check of its self
/// (lua/cfunction.rs over_luau_method, as lua/instance.rs checks a Rust method's). An instance that is gone passes, as there.
pub(crate) unsafe fn stack_instance_is_a(state: *mut ffi::lua_State, index: c_int, class: ClassId) -> bool {
    unsafe {
        let payload = ffi::lua_touserdatatagged(state, index, INSTANCE_TAG) as *const Payload;
        if payload.is_null() {
            return false;
        }
        let payload = &*payload;
        let engine = &*(*payload.api).engine;
        let id = InstanceId { index: payload.index, generation: payload.generation };
        let Ok(dom_state) = engine.state.try_borrow() else { return true };
        dom_state.dom.get(id).is_none_or(|instance| engine.reflection.class(instance.class).is_a(class))
    }
}

/// The manifest bundle placeholders ([`flags::BUNDLE_ROOT`]) among a Luau-implemented method's arguments (stack slots 2 and up)
/// become their bundles' instances first, as a Rust method's arguments do (lua/instance.rs reveal_arguments): the method works
/// on the instance the game has there
pub(crate) unsafe fn reveal_stack_arguments(state: *mut ffi::lua_State) {
    unsafe {
        let top = ffi::lua_gettop(state);
        for index in 2..=top {
            let payload = ffi::lua_touserdatatagged(state, index, INSTANCE_TAG) as *const Payload;
            if payload.is_null() {
                continue;
            }
            let payload = &*payload;
            let engine = &*(*payload.api).engine;
            let id = InstanceId { index: payload.index, generation: payload.generation };
            let placeholder = engine.state.try_borrow().is_ok_and(|dom_state| dom_state.dom.get(id).is_some_and(|instance| instance.has(flags::BUNDLE_ROOT)));
            if placeholder {
                super::instance::reveal_bundle(engine, id);
            }
        }
    }
}

#[inline]
/// The instance the stack value at `index` is, if any.
pub(crate) unsafe fn stack_instance(state: *mut ffi::lua_State, index: c_int) -> Option<InstanceId> {
    unsafe { arg_instance(state, index) }
}

unsafe fn arg_instance(state: *mut ffi::lua_State, index: c_int) -> Option<InstanceId> {
    unsafe {
        let payload = ffi::lua_touserdatatagged(state, index, INSTANCE_TAG) as *const Payload;
        if payload.is_null() {
            return None;
        }
        Some(InstanceId { index: (*payload).index, generation: (*payload).generation })
    }
}

#[inline]
unsafe fn arg_bytes<'a>(state: *mut ffi::lua_State, index: c_int) -> Option<&'a [u8]> {
    unsafe {
        if ffi::lua_type(state, index) != ffi::LUA_TSTRING {
            return None;
        }
        let mut len = 0usize;
        let data = ffi::lua_tolstring(state, index, &mut len);
        Some(std::slice::from_raw_parts(data as *const u8, len))
    }
}

#[inline]
unsafe fn push_bytes(state: *mut ffi::lua_State, bytes: &[u8]) {
    unsafe { ffi::lua_pushlstring_(state, bytes.as_ptr() as *const c_char, bytes.len()) }
}

/// Whether an instance is in the DataModel (its root is the game).
fn rooted(state: &State, id: InstanceId, game: Option<InstanceId>) -> bool {
    let Some(game) = game else { return false };
    let mut current = id;
    loop {
        match state.dom.get(current).and_then(|i| i.parent) {
            Some(parent) => current = parent,
            None => return current == game,
        }
    }
}

/// Pushes the userdata of an instance (the cached one, or a new one).
unsafe fn push_instance(state: *mut ffi::lua_State, api: &Api, dom_state: Option<&State>, id: InstanceId) {
    unsafe {
        ffi::lua_rawgeti_(state, REGISTRY, api.refs.instances);
        let cache = ffi::lua_gettop(state);
        push_instance_with(state, api, dom_state, id, cache);
        ffi::lua_remove(state, cache);
    }
}

/// `push_instance` with the userdata cache table at stack index `cache`.
#[inline]
unsafe fn push_instance_with(state: *mut ffi::lua_State, api: &Api, dom_state: Option<&State>, id: InstanceId, cache: c_int) {
    unsafe {
        let slot = id.index as c_int + 1;
        if ffi::lua_rawgeti_(state, cache, slot) == ffi::LUA_TUSERDATA {
            let payload = ffi::lua_touserdatatagged(state, -1, INSTANCE_TAG) as *const Payload;
            if !payload.is_null() && (*payload).generation == id.generation {
                crate::profiler::caches::hit(crate::profiler::caches::Cache::Wrappers);
                return;
            }
        }
        crate::profiler::caches::miss(crate::profiler::caches::Cache::Wrappers);
        crate::profiler::caches::instance_touched(id.index, id.generation);
        ffi::lua_pop(state, 1);
        let payload = ffi::lua_newuserdatataggedwithmetatable(state, PAYLOAD_SIZE, INSTANCE_TAG) as *mut Payload;
        let serial = match dom_state {
            Some(dom_state) => dom_state.dom.get(id).map_or(0, |instance| instance.serial),
            None => api.engine().state.try_borrow().ok().and_then(|s| s.dom.get(id).map(|instance| instance.serial)).unwrap_or(0),
        };
        payload.write(Payload { index: id.index, generation: id.generation, serial, api });
        ffi::lua_pushvalue(state, -1);
        // (the cache's growth is the engine's bookkeeping, not the script's: profiler::memory ENGINE_CACHE)
        crate::profiler::memory::bookkeeping(|| ffi::lua_rawseti_(state, cache, slot));
        api.note_created(id.index);
        // In the DataModel: anchored (identity holds while the instance is reachable)
        let in_game = match dom_state {
            Some(dom_state) => Some(rooted(dom_state, id, dom_state.collection.game)),
            None => api.engine().state.try_borrow().ok().map(|s| rooted(&s, id, s.collection.game)),
        };
        match in_game {
            Some(true) => {
                ffi::lua_rawgeti_(state, REGISTRY, api.refs.anchors);
                ffi::lua_pushvalue(state, -2);
                ffi::lua_rawseti_(state, -2, slot);
                ffi::lua_pop(state, 1);
                api.gc.borrow_mut().anchored[id.index as usize] = true;
            }
            Some(false) => {}
            None => api.moved.borrow_mut().push(Moved { id, subtree: false, unparented: false }),
        }
    }
}

/// `Instance.new(className, parent)` (InstanceModule.New) as a C function. A parent that is neither nil nor an Instance
/// raises Luau's `invalid argument #2 to 'new' (Instance expected, got number)` at the calling line, typeof's name for any
/// value (a thread, an Enum, a newproxy, an InstanceHandle alike), once the class name has passed (`Unable to create an
/// Instance of type "X"` comes first; measured, Studio 0.748, a client and a server alike:
/// tools/parity/probes/object_parameter_casts.luau).
unsafe extern "C-unwind" fn instance_new(state: *mut ffi::lua_State) -> c_int {
    crate::boundary::enter(state);
    // (host time: the call's time is its line's)
    let _time = unsafe { crate::luau_profile::ApiCall::new(state) };
    // A class name that is neither a string nor a number raises Luau's `invalid argument #1 to 'new' (string expected, got nil)` at
    // the calling line, typeof's name for any value, and none at all `missing argument #1 to 'new' (string expected)` (measured,
    // Studio 0.747, a client and a server: tools/parity/probes/instance_api_texts.luau)
    unsafe {
        let kind = ffi::lua_type(state, 1);
        if kind != ffi::LUA_TSTRING && kind != ffi::LUA_TNUMBER {
            super::cfunction::charge_raised(state, true);
            ffi::luaL_typeerror(state, 1, c"string".as_ptr())
        }
    }
    let bad_parent = std::cell::Cell::new(false);
    let out = guard(|| unsafe {
        let api = &*(ffi::lua_touserdata(state, ffi::lua_upvalueindex(1)) as *const Api);
        let engine = api.engine();
        let class_name = match arg_bytes(state, 1) {
            Some(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            None if ffi::lua_type(state, 1) == ffi::LUA_TNUMBER => {
                ffi::lua_pushvalue(state, 1);
                let mut len = 0usize;
                let data = ffi::lua_tolstring(state, -1, &mut len);
                let text = if data.is_null() {
                    String::new()
                } else {
                    String::from_utf8_lossy(std::slice::from_raw_parts(data as *const u8, len)).into_owned()
                };
                ffi::lua_pop(state, 1);
                text
            }
            None => String::new(),
        };
        // (a class whose making needs a capability the code lacks, or one a client never makes for a script: instance.rs
        // new_refusal; SAFETY: `state` is the running thread that called Instance.new)
        if let Some(message) = core::new_refusal(&class_name, engine.capabilities_of(state), !engine.options.edit_mode()) {
            let error = crate::ScriptError::plain(message);
            return Out::Raise(error.message, error.level);
        }
        let parent = arg_instance(state, 2);
        if parent.is_none() && ffi::lua_type(state, 2) > ffi::LUA_TNIL && engine.reflection.class_id(&class_name).is_some_and(|class| engine.reflection.class(class).creatable) {
            bad_parent.set(true);
            return Out::Ret(0);
        }
        // (the bundles waiting at the parent import first: they come before the new child, as in the game, where they are in
        // place: project::model_assets before_child)
        #[cfg(feature = "bundles")]
        if let Some(parent) = parent {
            crate::project::model_assets::before_child(engine, parent);
        }
        let created = {
            let hooks = engine.hooks.borrow();
            let mut dom_state = engine.state.borrow_mut();
            core::new_instance(&mut dom_state, &engine.reflection, &hooks, &class_name, parent)
        };
        match created {
            Ok(id) => {
                {
                    let dom_state = engine.state.borrow();
                    let class = dom_state.dom.at(id).class;
                    let cost = crate::cost::created(&engine.reflection, class);
                    api.charge(cost);
                    api.touched.borrow().book_kinds_with(cost, || crate::cost::created_kinds(&engine.reflection, class));
                    if crate::boundary::active() && api.muted.get() == 0 {
                        crate::boundary::record_named(crate::boundary::Kind::Create, "Instance", &format!("new({})", engine.reflection.class(class).name), cost);
                    }
                    {
                        let mut touched = api.touched.borrow_mut();
                        touched.mark(id.index); // (an instance made this frame is hot)
                        touched.count(|ops| ops.created += 1);
                    }
                    push_instance(state, api, Some(&dom_state), id);
                }
                sync_if_moved(state, api);
                Out::Ret(1)
            }
            Err(error) => Out::Raise(error.message, error.level),
        }
    });
    if bad_parent.get() {
        unsafe {
            super::cfunction::charge_raised(state, true);
            ffi::luaL_typeerror(state, 2, c"Instance".as_ptr())
        }
    }
    match out {
        Out::Ret(count) => count,
        Out::Raise(message, level) => unsafe { raise(state, message, level) },
        _ => 0,
    }
}

/// The `Instance.new` function.
pub fn instance_new_function(lua: &Lua, engine: &Engine) -> LuaResult<LuaFunction> {
    let api = api(engine).expect("raw Instance API not installed");
    let api_ptr = Rc::as_ptr(&api) as *mut c_void;
    unsafe {
        lua.exec_raw((), |state| {
            ffi::lua_pushlightuserdata(state, api_ptr);
            ffi::lua_pushcclosurek(state, instance_new, c"new".as_ptr(), 1, None);
        })
    }
}

/// `create(index, generation)`: the userdata factory Rust callers use.
unsafe extern "C-unwind" fn create_instance(state: *mut ffi::lua_State) -> c_int {
    unsafe {
        let api = &*(ffi::lua_touserdata(state, ffi::lua_upvalueindex(1)) as *const Api);
        let index = ffi::lua_tonumberx(state, 1, std::ptr::null_mut()) as u32;
        let generation = ffi::lua_tonumberx(state, 2, std::ptr::null_mut()) as u32;
        push_instance(state, api, None, InstanceId { index, generation });
        1
    }
}

unsafe extern "C" fn instance_dtor(_state: *mut ffi::lua_State, data: *mut c_void) {
    unsafe {
        let payload = &*(data as *const Payload);
        let api = &*payload.api;
        crate::profiler::caches::evicted(crate::profiler::caches::Cache::Wrappers, 1);
        if let Ok(mut gc) = api.gc.try_borrow_mut() {
            let index = payload.index as usize;
            if let Some(count) = gc.live.get_mut(index) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    gc.dead.push(payload.index);
                }
            }
        }
    }
}

/// Pushes a stored property value if C can (primitives, instances, mirrored enum items, datatype
/// values made anew); `false` leaves the stack unchanged.
unsafe fn push_value(state: *mut ffi::lua_State, api: &Api, dom_state: &State, _id: InstanceId, _name: NameId, value: Option<&Value>) -> bool {
    unsafe {
        match value {
            None | Some(Value::Nil) => ffi::lua_pushnil(state),
            Some(Value::Bool(b)) => ffi::lua_pushboolean(state, *b as c_int),
            Some(Value::Number(n)) => ffi::lua_pushnumber(state, *n),
            Some(Value::String(s)) => push_bytes(state, s.as_bytes()),
            Some(Value::EnumItem(item)) => {
                ffi::lua_rawgeti_(state, REGISTRY, api.refs.enums);
                let found = ffi::lua_rawgeti_(state, -1, *item as c_int + 1) != ffi::LUA_TNIL;
                ffi::lua_remove(state, -2);
                if !found {
                    ffi::lua_pop(state, 1);
                    return false;
                }
            }
            Some(Value::Instance(target)) => {
                // (a property holding a service Studio's own code made reads nil for game code, as a client's does:
                // services/studio_view.rs)
                if dom_state.dom.get(*target).is_some() && !crate::services::studio_view::hides(api.engine(), state, *target) {
                    push_instance(state, api, Some(dom_state), *target);
                } else {
                    ffi::lua_pushnil(state);
                }
            }
            // (a Vector3 is the native vector type)
            Some(Value::Vector3(v)) => ffi::lua_pushvector(state, v.x, v.y, v.z),
            // (each read is a new userdata, as a client's is: lua/instance.rs read_property. Made here and handed to the stack
            // through the bridge table, so the read stays on this path)
            Some(
                value @ (Value::UDim(_)
                | Value::UDim2(_)
                | Value::Vector2(_)
                | Value::Color3(_)
                | Value::Rect(_)
                | Value::NumberRange(_)
                | Value::NumberSequence(_)
                | Value::ColorSequence(_)
                | Value::Dom(_)),
            ) => {
                crate::profiler::caches::miss(crate::profiler::caches::Cache::Values);
                let Some(lua) = api.lua.try_upgrade() else { return false };
                let Ok(converted) = super::convert::to_lua(&lua, api.engine(), value) else { return false };
                if !api.push_bridged(state, converted) {
                    return false;
                }
            }
            Some(_) => return false,
        }
        true
    }
}

// __index

unsafe extern "C-unwind" fn meta_index(state: *mut ffi::lua_State) -> c_int {
    crate::boundary::enter(state);
    crate::boundary::access_begin(state);
    // (host time: the call's time is its line's)
    let _time = unsafe { crate::luau_profile::ApiCall::new(state) };
    let out = guard(|| unsafe { index_fast(state) });
    let count = match out {
        Out::Ret(count) => count,
        Out::Raise(message, level) => unsafe { raise(state, message, level) },
        _ => unsafe { index_slow(state) },
    };
    crate::boundary::access_end(state, false);
    count
}

/// What a read's value adds to its price (cost.rs `read_value`), charged and booked to the read's boundary crossing
fn read_extra(api: &Api, seconds: f64) {
    if seconds > 0.0 {
        api.charge(seconds);
        crate::boundary::add_cost(seconds);
    }
}

unsafe fn index_fast(state: *mut ffi::lua_State) -> Out {
    unsafe {
        let Some((api, id)) = this(state) else { return Out::Slow };
        let engine = api.engine();
        let mut atom: c_int = 0;
        let key = ffi::lua_tostringatom(state, 2, &mut atom);
        let dom_state = engine.state.borrow();
        let instance = dom_state.dom.at(id);
        let (mut class, placeholder, serial) = (instance.class, instance.has(flags::BUNDLE_ROOT), instance.serial);
        if key.is_null() {
            drop(dom_state);
            let cost = crate::cost::READ + api.touched.borrow_mut().touch(id.index, class, serial);
            api.charge(cost);
            return Out::Slow;
        }
        let mut name = name_of(api, key, atom);
        // (a bundle's placeholder a script holds becomes the bundle's instance before anything but
        // its name or parent, which are the instance's too, is read)
        let mut read = match name {
            Some(name) if !placeholder => api.member(class, name),
            _ => EMPTY_MEMBER,
        };
        if !placeholder && !read.placed && !matches!(read.read, Read::Child | Read::Event | Read::Slow) {
            // Fast path: known member on non-placeholder, non-placed instance -> 1 dom_state borrow, 1 touched borrow!
            if crate::cost::tally_enabled() {
                crate::cost::tally_member("read", &engine.reflection.class(class).name, || std::ffi::CStr::from_ptr(key).to_string_lossy().into_owned());
            }
            let used = name.unwrap_or(crate::cost::CHILD_LOOKUP);
            let (touch, first) = {
                let mut touched = api.touched.borrow_mut();
                (touched.touch(id.index, class, serial), touched.first_use(crate::cost::MemberUse::Read, used))
            };
            let total = crate::cost::READ + touch + first;
            api.charge(total);
            api.cross(crate::boundary::Kind::Get, class, name, false, id, total, true);
            return match read.read {
                Read::Plain => {
                    let prop = read.name;
                    let value = dom_state.dom.raw_get(id, prop);
                    read_extra(api, crate::cost::read_value(value));
                    if push_value(state, api, &dom_state, id, prop, value) { Out::Ret(1) } else { Out::Slow }
                }
                Read::Name => {
                    read_extra(api, crate::cost::READ_STRING_EXTRA);
                    let instance = dom_state.dom.at(id);
                    match instance.stored(K::Name as NameId) {
                        Some(Value::String(name)) => push_bytes(state, name.as_bytes()),
                        Some(_) => push_bytes(state, b""),
                        None => push_bytes(state, instance.name.as_bytes()),
                    }
                    Out::Ret(1)
                }
                Read::Parent => {
                    match dom_state.dom.at(id).parent {
                        Some(parent) => {
                            read_extra(api, crate::cost::READ_INSTANCE_EXTRA);
                            push_instance(state, api, Some(&dom_state), parent)
                        }
                        None => ffi::lua_pushnil(state),
                    }
                    Out::Ret(1)
                }
                Read::ClassName => {
                    read_extra(api, crate::cost::READ_STRING_EXTRA);
                    push_bytes(state, engine.reflection.class(class).name.as_bytes());
                    Out::Ret(1)
                }
                Read::SoundTimePosition => {
                    ffi::lua_pushnumber(state, crate::world::sound::fast_time_position(&dom_state, id, read.name));
                    Out::Ret(1)
                }
                Read::SoundIsPlaying => {
                    ffi::lua_pushboolean(state, crate::world::sound::fast_is_playing(&dom_state, id) as c_int);
                    Out::Ret(1)
                }
                Read::SoundIsPaused => {
                    ffi::lua_pushboolean(state, (!crate::world::sound::fast_is_playing(&dom_state, id)) as c_int);
                    Out::Ret(1)
                }
                Read::SoundIsLoaded => match crate::world::sound::fast_is_loaded(&dom_state, id) {
                    Some(loaded) => {
                        ffi::lua_pushboolean(state, loaded as c_int);
                        Out::Ret(1)
                    }
                    None => Out::Slow,
                },
                Read::SoundTimeLength => match crate::world::sound::fast_time_length(&dom_state, id) {
                    Some(length) => {
                        ffi::lua_pushnumber(state, length);
                        Out::Ret(1)
                    }
                    None => Out::Slow,
                },
                Read::Method => {
                    if read.index_fn == 0 {
                        return Out::Slow;
                    }
                    ffi::lua_rawgeti_(state, REGISTRY, api.refs.functions);
                    ffi::lua_rawgeti_(state, -1, read.index_fn);
                    Out::Ret(1)
                }
                _ => Out::Slow,
            };
        }
        drop(dom_state);
        let cost = crate::cost::READ + api.touched.borrow_mut().touch(id.index, class, serial);
        api.charge(cost);
        if placeholder {
            if name != Some(K::Name as NameId) && name != Some(K::Parent as NameId) {
                linstance::reveal_bundle(engine, id);
                class = engine.state.borrow().dom.at(id).class;
            }
            read = match name {
                Some(name) => api.member(class, name),
                None => EMPTY_MEMBER,
            };
        }
        if crate::cost::tally_enabled() {
            crate::cost::tally_member("read", &engine.reflection.class(class).name, || std::ffi::CStr::from_ptr(key).to_string_lossy().into_owned());
        }
        // A key that names no member and no child reads the member it names with its first letter upper-cased
        // (`part.anchored`, instance.rs `get`): only after the child lookup has missed, so exact names never pay for it
        let mut child = None;
        let mut lower_first = 0.0;
        if matches!(read.read, Read::Child) {
            let bytes = arg_bytes(state, 2).unwrap_or_default();
            materialize_named(engine, id);
            child = engine.state.borrow().dom.find_child(id, bytes);
            // (a service Studio's own code made, which game code does not see: the slow path reads it as the client does,
            // services/studio_view.rs)
            if child.is_some_and(|found| crate::services::studio_view::hides(engine, state, found)) {
                return Out::Slow;
            }
            if child.is_none()
                && let Some(target) = engine.reflection.upper_first_id(bytes)
            {
                let member = api.member(class, target);
                if !matches!(member.read, Read::Child) {
                    // (the child lookup that missed is the engine's code too: its first use in the frame is charged)
                    lower_first = crate::cost::LOWER_FIRST + api.touched.borrow_mut().first_use(crate::cost::MemberUse::Read, crate::cost::CHILD_LOOKUP);
                    api.charge(lower_first);
                    name = Some(target);
                    read = member;
                }
            }
        }
        // (the engine's code for the member, cold at the frame's first use: cost.rs FIRST_READ)
        let used = match name {
            Some(name) if !matches!(read.read, Read::Child) => name,
            _ => crate::cost::CHILD_LOOKUP,
        };
        let first = api.touched.borrow_mut().first_use(crate::cost::MemberUse::Read, used);
        if first > 0.0 {
            api.charge(first);
        }
        api.cross(crate::boundary::Kind::Get, class, name, matches!(read.read, Read::Child), id, cost + lower_first + first, true);
        // (a part's place or motion: a client works it out again where its assembly moved, keeping its motion: world/gravity.rs)
        if read.placed {
            let walk = crate::world::gravity::placed_read(&mut engine.state.borrow_mut(), &engine.reflection, id);
            read_extra(api, walk);
        }
        match read.read {
            Read::Plain => {
                let name = read.name;
                let dom_state = engine.state.borrow();
                let value = dom_state.dom.raw_get(id, name);
                read_extra(api, crate::cost::read_value(value));
                if push_value(state, api, &dom_state, id, name, value) { Out::Ret(1) } else { Out::Slow }
            }
            Read::Name => {
                read_extra(api, crate::cost::READ_STRING_EXTRA);
                let dom_state = engine.state.borrow();
                let instance = dom_state.dom.at(id);
                match instance.stored(K::Name as NameId) {
                    Some(Value::String(name)) => push_bytes(state, name.as_bytes()),
                    Some(_) => push_bytes(state, b""),
                    // the class's default name, which is not always the class's own (a BoolValue is "Value", a
                    // BindableEvent "Event", a WedgePart "Wedge": Studio's defaults in data/reflection.json; measured in a
                    // playing client for BindableEvent, tools/parity/probes/instances.luau)
                    None => push_bytes(state, instance.name.as_bytes()),
                }
                Out::Ret(1)
            }
            Read::Parent => {
                let dom_state = engine.state.borrow();
                match dom_state.dom.at(id).parent {
                    Some(parent) => {
                        read_extra(api, crate::cost::READ_INSTANCE_EXTRA);
                        push_instance(state, api, Some(&dom_state), parent)
                    }
                    None => ffi::lua_pushnil(state),
                }
                Out::Ret(1)
            }
            Read::ClassName => {
                read_extra(api, crate::cost::READ_STRING_EXTRA);
                push_bytes(state, engine.reflection.class(class).name.as_bytes());
                Out::Ret(1)
            }
            Read::SoundTimePosition => {
                let dom_state = engine.state.borrow();
                ffi::lua_pushnumber(state, crate::world::sound::fast_time_position(&dom_state, id, read.name));
                Out::Ret(1)
            }
            Read::SoundIsPlaying => {
                let dom_state = engine.state.borrow();
                ffi::lua_pushboolean(state, crate::world::sound::fast_is_playing(&dom_state, id) as c_int);
                Out::Ret(1)
            }
            Read::SoundIsPaused => {
                let dom_state = engine.state.borrow();
                ffi::lua_pushboolean(state, (!crate::world::sound::fast_is_playing(&dom_state, id)) as c_int);
                Out::Ret(1)
            }
            Read::SoundIsLoaded => {
                let dom_state = engine.state.borrow();
                match crate::world::sound::fast_is_loaded(&dom_state, id) {
                    Some(loaded) => {
                        ffi::lua_pushboolean(state, loaded as c_int);
                        Out::Ret(1)
                    }
                    None => Out::Slow,
                }
            }
            Read::SoundTimeLength => {
                let dom_state = engine.state.borrow();
                match crate::world::sound::fast_time_length(&dom_state, id) {
                    Some(length) => {
                        ffi::lua_pushnumber(state, length);
                        Out::Ret(1)
                    }
                    None => Out::Slow,
                }
            }
            Read::Method => {
                if read.index_fn == 0 {
                    return Out::Slow;
                }
                ffi::lua_rawgeti_(state, REGISTRY, api.refs.functions);
                ffi::lua_rawgeti_(state, -1, read.index_fn);
                Out::Ret(1)
            }
            Read::Event => {
                let signal = core::event_signal(&mut engine.state.borrow_mut(), &engine.reflection, id, name.unwrap_or_default());
                ffi::lua_rawgeti_(state, REGISTRY, api.refs.signals);
                if ffi::lua_rawgeti_(state, -1, signal as c_int + 1) == ffi::LUA_TNIL {
                    ffi::lua_pop(state, 2);
                    return Out::Slow;
                }
                Out::Ret(1)
            }
            Read::Child => {
                let Some(child) = child else { return Out::Slow };
                read_extra(api, crate::cost::READ_CHILD_EXTRA);
                linstance::reached(engine, child);
                let dom_state = engine.state.borrow();
                push_instance(state, api, Some(&dom_state), child);
                Out::Ret(1)
            }
            Read::Slow => Out::Slow,
        }
    }
}

unsafe fn index_slow(state: *mut ffi::lua_State) -> c_int {
    unsafe {
        let Some((api, _)) = this(state) else { raise(state, "invalid Instance".into(), 0) };
        ffi::lua_settop(state, 2);
        ffi::lua_rawgeti_(state, REGISTRY, api.refs.slow_index);
        ffi::lua_pushvalue(state, 1);
        ffi::lua_pushvalue(state, 2);
        ffi::lua_call(state, 2, 3);
        if ffi::lua_type(state, -2) == ffi::LUA_TNIL {
            ffi::lua_pop(state, 2);
            return 1;
        }
        let level = ffi::lua_tonumberx(state, -1, std::ptr::null_mut()) as c_int;
        ffi::lua_pop(state, 1);
        raise_top(state, level)
    }
}

// __newindex

unsafe extern "C-unwind" fn meta_newindex(state: *mut ffi::lua_State) -> c_int {
    crate::trace::enter(state);
    crate::boundary::enter(state);
    crate::boundary::access_begin(state);
    // (host time: the call's time is its line's)
    let _time = unsafe { crate::luau_profile::ApiCall::new(state) };
    let out = guard(|| unsafe { newindex_fast(state) });
    match out {
        Out::Ret(_) => {}
        Out::Raise(message, level) => unsafe {
            super::cfunction::charge_raised_extra(state, write_refused_price(message.as_bytes(), c_int::from(level)));
            raise(state, message, level)
        },
        _ => unsafe { newindex_slow(state) },
    }
    unsafe {
        if let Some((api, _)) = this(state) {
            sync_if_moved(state, api);
        }
    }
    crate::boundary::access_end(state, true);
    0
}

unsafe fn newindex_fast(state: *mut ffi::lua_State) -> Out {
    unsafe {
        let Some((api, id)) = this(state) else { return Out::Slow };
        let mut atom: c_int = 0;
        let key = ffi::lua_tostringatom(state, 2, &mut atom);
        if key.is_null() {
            return Out::Slow;
        }
        let Some(name) = name_of(api, key, atom) else { return Out::Slow };
        let engine = api.engine();
        let (mut class, placeholder) = {
            let dom_state = engine.state.borrow();
            let instance = dom_state.dom.at(id);
            (instance.class, instance.has(flags::BUNDLE_ROOT))
        };
        if placeholder {
            linstance::reveal_bundle(engine, id);
            class = engine.state.borrow().dom.at(id).class;
        }
        let member = api.member(class, name);
        let kind = ffi::lua_type(state, 3);
        match member.write {
            Write::Plain(property) => {
                let info = engine.reflection.property(property);
                let value = match (info.script_type, kind) {
                    (ScriptType::Number, ffi::LUA_TNUMBER) => {
                        let number = super::convert::number_for(engine, info, ffi::lua_tonumberx(state, 3, std::ptr::null_mut()));
                        // (a number the property refuses raises on the general path: convert.rs refused_number)
                        if info.limits == crate::reflection::Limits::Positive && !(number > 0.0) {
                            return Out::Slow;
                        }
                        Value::Number(number)
                    }
                    (ScriptType::Boolean, ffi::LUA_TBOOLEAN) => Value::Bool(ffi::lua_toboolean(state, 3) != 0),
                    (ScriptType::Boolean, ffi::LUA_TNIL) => Value::Bool(false),
                    (ScriptType::String, ffi::LUA_TSTRING) => Value::String(Str::new(arg_bytes(state, 3).unwrap_or_default())),
                    (ScriptType::Instance, ffi::LUA_TNIL) => Value::Nil,
                    (ScriptType::Instance, ffi::LUA_TUSERDATA) => match arg_instance(state, 3) {
                        // (an Instance of a class the property does not take: the fallback raises, convert.rs cast_instance)
                        Some(target) if info.instance_class.is_none_or(|class| linstance::is_of(engine, target, class)) => Value::Instance(target),
                        _ => return Out::Slow,
                    },
                    (ScriptType::EnumItem, ffi::LUA_TUSERDATA) if info.enum_name.is_some() => {
                        ffi::lua_rawgeti_(state, REGISTRY, api.refs.enum_ids);
                        ffi::lua_pushvalue(state, 3);
                        let found = ffi::lua_rawget(state, -2) == ffi::LUA_TNUMBER;
                        let item = ffi::lua_tonumberx(state, -1, std::ptr::null_mut()) as u32;
                        ffi::lua_pop(state, 2);
                        if !found || Some(engine.reflection.enum_item_info(item).enum_type) != info.enum_type {
                            return Out::Slow;
                        }
                        Value::EnumItem(item)
                    }
                    // Datatypes, strings for numbers / enums, ...: Coerce on the value as mlua
                    // sees it (its errors are left to the fallback)
                    _ => match bridged_coerce(state, api, engine, info, 3) {
                        Some(value) => value,
                        None => return Out::Slow,
                    },
                };
                linstance::script_set_property_planned(engine, id, member.name, value, &member.write_plan);
                Out::Ret(0)
            }
            Write::Volume(property) => {
                let value = if kind == ffi::LUA_TNUMBER {
                    let mut number = ffi::lua_tonumberx(state, 3, std::ptr::null_mut()) as f32 as f64;
                    linstance::volume_for(engine, id, member.name, &mut number);
                    Value::Number(number)
                } else {
                    let info = engine.reflection.property(property);
                    let Some(mut value) = bridged_coerce(state, api, engine, info, 3) else {
                        return Out::Slow;
                    };
                    if let Value::Number(number) = &mut value {
                        linstance::volume_for(engine, id, member.name, number);
                    }
                    value
                };
                linstance::script_set_property_planned(engine, id, member.name, value, &member.write_plan);
                Out::Ret(0)
            }
            Write::Parent => {
                let parent = match kind {
                    ffi::LUA_TNIL => None,
                    _ => match arg_instance(state, 3) {
                        Some(parent) => Some(parent),
                        None => return Out::Slow,
                    },
                };
                // (priced by the reparenting itself: instance.rs set_parent adds its charge to this crossing; a write of the
                // parent it has changes nothing and costs cost.rs PARENT_KEPT)
                let changed = engine.state.borrow().dom.get(id).is_none_or(|instance| instance.parent != parent);
                api.cross(crate::boundary::Kind::Set, class, Some(K::Parent as NameId), false, id, 0.0, changed);
                match linstance::set_parent(engine, id, parent) {
                    Ok(()) => {
                        if !changed {
                            linstance::charge_parent_kept(engine);
                        }
                        Out::Ret(0)
                    }
                    Err(Flow::Error(error)) => Out::Raise(error.message, error.level),
                    Err(_) => Out::Slow,
                }
            }
            Write::Name => {
                // (a number is written as its text, as the setter writes it, so a number written again changes nothing and costs
                // an unchanged write: measured, Studio 0.747, a headless client and a server, a Folder's Name written 5 again and
                // again 0.074-0.079 us against "5" 0.065, where ree charged a changed write each time, 0.33)
                if kind == ffi::LUA_TNUMBER {
                    ffi::lua_tolstring(state, 3, std::ptr::null_mut());
                }
                let Some(bytes) = arg_bytes(state, 3) else { return Out::Slow };
                linstance::script_set_property_planned(engine, id, K::Name as NameId, Value::String(Str::new(bytes)), &member.write_plan);
                Out::Ret(0)
            }
            Write::Slow => Out::Slow,
        }
    }
}

/// Coerce of the value at `index` (passed to Rust through the bridge table); `None` when it
/// fails (the fallback raises the error).
unsafe fn bridged_coerce(
    state: *mut ffi::lua_State,
    api: &Api,
    engine: &Engine,
    info: &crate::reflection::PropertyInfo,
    index: c_int,
) -> Option<Value> {
    unsafe {
        if ffi::lua_checkstack(state, 2) == 0 {
            return None;
        }
        let kind = ffi::lua_rawgeti_(state, REGISTRY, api.bridge.registry_ref());
        if kind != ffi::LUA_TTABLE {
            ffi::lua_pop(state, 1);
            return None;
        }
        ffi::lua_pushvalue(state, index);
        ffi::lua_rawseti_(state, -2, 1);
        ffi::lua_pop(state, 1);
    }
    let value: Option<LuaValue> = api.bridge.table.raw_get(1).ok();
    let _ = api.bridge.table.raw_set(1, LuaValue::Nil);
    let lua = api.lua.try_upgrade()?;
    let value = value?;
    super::convert::coerce(&lua, engine, info, &value).ok()
}

unsafe fn newindex_slow(state: *mut ffi::lua_State) {
    unsafe {
        let Some((api, _)) = this(state) else { raise(state, "invalid Instance".into(), 0) };
        ffi::lua_settop(state, 3);
        ffi::lua_rawgeti_(state, REGISTRY, api.refs.slow_newindex);
        ffi::lua_pushvalue(state, 1);
        ffi::lua_pushvalue(state, 2);
        ffi::lua_pushvalue(state, 3);
        ffi::lua_call(state, 3, 2);
        if ffi::lua_type(state, -2) == ffi::LUA_TNIL {
            ffi::lua_pop(state, 2);
            return;
        }
        let level = ffi::lua_tonumberx(state, -1, std::ptr::null_mut()) as c_int;
        ffi::lua_pop(state, 1);
        if ffi::lua_type(state, -1) == ffi::LUA_TSTRING {
            let mut length = 0usize;
            let text = ffi::lua_tolstring(state, -1, &mut length);
            let price = write_refused_price(std::slice::from_raw_parts(text.cast::<u8>(), length), level);
            super::cfunction::charge_raised_extra(state, price);
        }
        raise_top(state, level)
    }
}

/// What a client spends on a property write it refuses past the error's own price (lua/cfunction.rs charge_raised), told by the
/// error's words (measured, Studio 0.747, a playing client and a server: cost.rs WRITE_REFUSED, WRITE_CAST_REFUSED): a value of the
/// wrong type for a property that is no enum ("Unable to assign property Size. Vector3 expected, got string"), and the other
/// refusals (read only, an enum's unknown item or a value an enum cannot take, an Instance of a class the property does not take, a
/// locked Parent, a circular one). An error raised at the script's line (a Parent written a number) and a member that is not (an
/// unknown member's write) cost the error alone.
fn write_refused_price(message: &[u8], level: c_int) -> f64 {
    let contains = |text: &[u8], needle: &[u8]| text.windows(needle.len()).any(|window| window == needle);
    if level != 0 {
        return 0.0;
    }
    if let Some(rest) = message.strip_prefix(b"Unable to assign property ") {
        // (the property's name, then ". " and why: "Property is read only", "Invalid value ... for enum", "EnumItem, number, or
        // string expected, got ...", "EnumItem of type ... expected, got ...", "<Type> expected, got <type>")
        let reason = rest.windows(2).position(|pair| pair == b". ").map_or(rest, |at| &rest[at + 2..]);
        let enum_or_rule = reason.starts_with(b"EnumItem") || reason.starts_with(b"Invalid value") || !contains(reason, b" expected, got ");
        return if enum_or_rule { crate::cost::WRITE_REFUSED } else { crate::cost::WRITE_CAST_REFUSED };
    }
    let class = message.starts_with(b"Expected ") && contains(message, b" got ") && message.ends_with(b".");
    if class || message.starts_with(b"The Parent property of ") || contains(message, b" would result in circular reference") {
        crate::cost::WRITE_REFUSED
    } else {
        0.0
    }
}

// __namecall

unsafe extern "C-unwind" fn meta_namecall(state: *mut ffi::lua_State) -> c_int {
    crate::trace::enter(state);
    crate::boundary::enter(state);
    // (host time: the call's time is its line's)
    let _time = unsafe { crate::luau_profile::ApiCall::new(state) };
    let out = guard(|| unsafe { namecall_fast(state) });
    match out {
        Out::Ret(count) => count,
        Out::Raise(message, level) => unsafe { raise(state, message, level) },
        Out::General => unsafe { namecall_general(state) },
        Out::NotMethod | Out::Slow => unsafe { namecall_index(state) },
    }
}

/// After a yield: the results are the stack. A Luau method that yielded inside its call leaves them
/// above the frame's top (the VM lowered it to the call's base when it yielded), so the frame grows
/// over them first, as Luau's own continuations do (luaB_pcallcont); reading them otherwise fails
/// the VM's stack checks, which are compiled in (cc defines no NDEBUG) and break into a debugger.
unsafe extern "C-unwind" fn namecall_continue(state: *mut ffi::lua_State, _status: c_int) -> c_int {
    unsafe {
        ffi::lua_rawcheckstack(state, 1);
        namecall_finish(state, None)
    }
}

/// The member's function (made by the `resolve_call` fallback the first time), called with the
/// arguments; protocol results raise or yield from here.
unsafe fn namecall_general(state: *mut ffi::lua_State) -> c_int {
    unsafe {
        let Some((api, id)) = this(state) else { raise(state, "invalid Instance".into(), 0) };
        let mut atom: c_int = 0;
        let key = ffi::lua_namecallatom(state, &mut atom);
        if key.is_null() {
            raise(state, "invalid namecall".into(), 0)
        }
        // (the method namecall_fast found: by the key, or by the key with its first letter upper-cased)
        let class = api.engine().state.borrow().dom.at(id).class;
        let (name, slot) = match method_member(api, class, key, name_of(api, key, atom)) {
            Some((name, member, _)) => (Some(name), member.call_fn),
            None => (None, 0),
        };
        if slot != 0 {
            ffi::lua_rawgeti_(state, REGISTRY, api.refs.functions);
            ffi::lua_rawgeti_(state, -1, slot);
            ffi::lua_remove(state, -2);
        } else {
            ffi::lua_rawgeti_(state, REGISTRY, api.refs.resolve_call);
            ffi::lua_pushvalue(state, 1);
            match name {
                Some(name) => push_bytes(state, api.engine().reflection.name(name).as_bytes()),
                None => ffi::lua_pushstring_(state, key),
            }
            ffi::lua_call(state, 2, 1);
            if ffi::lua_type(state, -1) == ffi::LUA_TNIL {
                ffi::lua_pop(state, 1);
                return namecall_index(state);
            }
        }
        ffi::lua_insert(state, 1);
        let count = ffi::lua_gettop(state) - 1;
        // (the call is priced: a Luau method's function, shared with its value, charges nothing more: [`charge_luau_value_call`])
        if let Some(name) = name {
            NAMECALLED.with(|called| called.set(name));
        }
        ffi::lua_call(state, count, ffi::LUA_MULTRET);
        NAMECALLED.with(|called| called.set(NameId::MAX));
        if ffi::lua_status(state) != ffi::LUA_OK {
            // the Luau method yielded: namecall_continue finishes when it returns
            return -1;
        }
        namecall_finish(state, Some(api))
    }
}

/// Results of a member function (the whole stack): protocol errors and yields, else returned.
unsafe fn namecall_finish(state: *mut ffi::lua_State, api: Option<&Api>) -> c_int {
    unsafe {
        let count = ffi::lua_gettop(state);
        if count >= 1
            && ffi::lua_type(state, 1) == ffi::LUA_TLIGHTUSERDATA
            && ffi::lua_tolightuserdata(state, 1) == super::signal_marker_ptr()
        {
            let kind = ffi::lua_tonumberx(state, 2, std::ptr::null_mut()) as c_int;
            if kind == 1 {
                let level = ffi::lua_tonumberx(state, 4, std::ptr::null_mut()) as c_int;
                ffi::lua_settop(state, 3);
                raise_top(state, level)
            }
            ffi::lua_settop(state, 0);
            if let Some(api) = api {
                sync_if_moved(state, api);
            }
            return ffi::lua_yield(state, 0);
        }
        if let Some(api) = api {
            sync_if_moved(state, api);
        }
        count
    }
}

/// A method call whose key names no method of the instance, by its own name or with its first letter upper-cased: a client
/// raises `<key> is not a valid member of <Class> "<full name>"` for a property, an event, a callback or a child as for an
/// unknown key (measured: `part:Anchored()`, `part:touched()`, a child's name; tools/parity/probes/camelcase.luau).
unsafe fn namecall_index(state: *mut ffi::lua_State) -> c_int {
    unsafe {
        let Some((api, id)) = this(state) else { raise(state, "invalid Instance".into(), 0) };
        let key = ffi::lua_namecallatom(state, std::ptr::null_mut());
        if key.is_null() {
            raise(state, "invalid namecall".into(), 0)
        }
        let engine = api.engine();
        if engine.state.borrow().dom.at(id).has(flags::BUNDLE_ROOT) {
            linstance::reveal_bundle(engine, id);
        }
        let message = linstance::not_a_member_message(engine, id, std::ffi::CStr::from_ptr(key).to_bytes());
        raise(state, message, 0)
    }
}

/// The member a method call `instance:key(...)` runs: the exact name's, else (a key that names no method of the class) the
/// method the key names with its first letter upper-cased (`part:getPropertyChangedSignal`, docs/engine.md "Member names"),
/// with what finding it that way adds to the call's price (cost.rs LOWER_FIRST); else the exact name's member that is no
/// method, if any.
unsafe fn method_member(api: &Api, class: ClassId, key: *const c_char, exact: Option<NameId>) -> Option<(NameId, Member, f64)> {
    let exact = exact.map(|name| (name, api.member(class, name)));
    if let Some((name, member)) = exact
        && !matches!(member.call, Call::NotMethod)
    {
        return Some((name, member, 0.0));
    }
    let bytes = unsafe { std::ffi::CStr::from_ptr(key) }.to_bytes();
    if let Some(target) = api.engine().reflection.upper_first_id(bytes) {
        let member = api.member(class, target);
        if !matches!(member.call, Call::NotMethod) {
            return Some((target, member, crate::cost::LOWER_FIRST));
        }
    }
    exact.map(|(name, member)| (name, member, 0.0))
}

unsafe fn namecall_fast(state: *mut ffi::lua_State) -> Out {
    unsafe {
        let Some((api, id)) = this(state) else { return Out::Raise("invalid Instance".into(), 0) };
        let mut atom: c_int = 0;
        let key = ffi::lua_namecallatom(state, &mut atom);
        if key.is_null() {
            return Out::Raise("invalid namecall".into(), 0);
        }
        let exact = name_of(api, key, atom);
        if exact.is_none() && !(*key as u8).is_ascii_lowercase() {
            return Out::NotMethod;
        }
        let engine = api.engine();
        let (mut class, placeholder, serial) = {
            let dom_state = engine.state.borrow();
            let instance = dom_state.dom.at(id);
            (instance.class, instance.has(flags::BUNDLE_ROOT), instance.serial)
        };
        if placeholder {
            linstance::reveal_bundle(engine, id);
            class = engine.state.borrow().dom.at(id).class;
        }
        let Some((name, member, lower_first)) = method_member(api, class, key, exact) else { return Out::NotMethod };
        charge_method(api, engine, id, class, serial, name, &member, lower_first, true);
        match member.call {
            Call::Base(base) => base_call(state, api, engine, id, class, base),
            Call::Function => Out::General,
            Call::NotMethod => Out::NotMethod,
        }
    }
}

/// What a method's call costs the work clock beyond the call itself, charged (and crossed for the boundary profile): the method's own
/// price (cost.rs method, `extra` beside it), the instance's first touch in the frame, with `first_call` the method's first call in the
/// frame (its code cold: cost.rs FIRST_CALL), and PivotTo's cold parts.
#[allow(clippy::too_many_arguments)]
fn charge_method(api: &Api, engine: &Engine, id: InstanceId, class: ClassId, serial: u32, name: NameId, member: &Member, extra: f64, first_call: bool) {
    if crate::cost::tally_enabled() {
        crate::cost::tally_member("call", &engine.reflection.class(class).name, || engine.reflection.name(name).to_string());
    }
    let (cost, is_pivot) = {
        let mut touched = api.touched.borrow_mut();
        // (where the method's own price came from: cost.rs method_kinds)
        touched.book_kinds_with(member.cost as f64, || crate::cost::method_kinds(engine.reflection.name(name)));
        let first = if first_call { touched.first_use(crate::cost::MemberUse::Call, name) } else { 0.0 };
        (member.cost as f64 + touched.touch(id.index, class, serial) + first + extra, touched.pivot_to == Some(name))
    };
    // (PivotTo: the frame's first one, and the parts it carries and what hangs on them that the frame had not touched: cost.rs
    // Path::Pivot, priced here so the engine's Luau body is unchanged)
    let cost = if is_pivot { cost + linstance::pivot_cold(engine, id) } else { cost };
    api.charge(cost);
    api.cross(crate::boundary::Kind::Method, class, Some(name), false, id, cost, true);
}

thread_local! {
    /// The method a `:` call is about to run through its member function ([`namecall_general`]), whose price [`namecall_fast`]
    /// charged: a Luau method's function, which a function value shares, takes it ([`namecalled`]) and charges nothing more.
    static NAMECALLED: Cell<NameId> = const { Cell::new(NameId::MAX) };
}

/// Whether the running call of method `name`'s function came from a `:` call ([`NAMECALLED`], taken), not from its function value.
pub(crate) fn namecalled(name: NameId) -> bool {
    NAMECALLED.with(|called| {
        let was = called.get() == name;
        if was {
            called.set(NameId::MAX);
        }
        was
    })
}

/// A method called through its function value (`local f = workspace.Raycast; f(workspace, ...)`, `pcall(part.GetAttribute, part,
/// "a")`, a value called on another instance of the class) costs a client what the `:` call costs (roblox-sim 0.747, a headless
/// playing client, seven sessions of 15-sample medians of 200 calls scaled by a gauge in each sample, the value's call against the
/// `:` call: FindFirstChild 0.072 / 0.073 us, IsA 0.041 / 0.041, GetAttribute 0.067 / 0.064, GetChildren of five 0.128 / 0.121,
/// GetPivot 0.070 / 0.067, SetAttribute 0.097 / 0.095, GetFullName 0.064 / 0.064, IsDescendantOf 0.052 / 0.050, WaitForChild 0.070
/// / 0.069, GetPropertyChangedSignal 0.289 / 0.264, Raycast 0.567 / 0.564, a missing Raycast 0.411 / 0.397), where ree charged the
/// function's own call alone (0.03 us).
/// So the value's call is priced as [`namecall_fast`] prices the `:` call, but for the method's first call in the frame, which the
/// function's own first call stands for (cfunction.rs Kind::Served); the method's behaviour then charges what the `:` call's inline
/// path does ([`base_call`]: a list's entries, a property signal, the ancestors walked). Charged once self passed its check.
pub(crate) fn charge_value_call(engine: &Engine, id: InstanceId, name: NameId) {
    let Some(api) = api(engine) else { return };
    let (class, serial) = {
        let state = engine.state.borrow();
        let Some(instance) = state.dom.get(id) else { return };
        ((!instance.has(flags::BUNDLE_ROOT)).then_some(instance.class), instance.serial)
    };
    let class = match class {
        Some(class) => class,
        None => {
            linstance::reveal_bundle(engine, id);
            engine.state.borrow().dom.at(id).class
        }
    };
    let member = api.member(class, name);
    if !matches!(member.call, Call::NotMethod) {
        charge_method(&api, engine, id, class, serial, name, &member, 0.0, false);
    }
}

/// [`charge_value_call`]'s price for a method implemented in the engine's Luau, whose one function a `:` call runs too: charged unless the
/// `:` call charged it ([`namecalled`]). Self is the stack's first value, its class checked already.
pub(crate) unsafe fn charge_luau_value_call(state: *mut ffi::lua_State, name: NameId) {
    unsafe {
        if namecalled(name) {
            return;
        }
        let Some((api, id)) = this(state) else { return };
        let engine = api.engine();
        let Some((class, serial)) = engine.state.try_borrow().ok().and_then(|state| state.dom.get(id).map(|instance| (instance.class, instance.serial))) else { return };
        let member = api.member(class, name);
        if !matches!(member.call, Call::NotMethod) {
            charge_method(api, engine, id, class, serial, name, &member, 0.0, false);
        }
    }
}

unsafe fn push_optional_instance(state: *mut ffi::lua_State, api: &Api, engine: &Engine, id: Option<InstanceId>) -> Out {
    unsafe {
        match id {
            Some(id) => {
                let dom_state = engine.state.borrow();
                push_instance(state, api, Some(&dom_state), id);
            }
            None => ffi::lua_pushnil(state),
        }
        Out::Ret(1)
    }
}

unsafe fn push_instance_list(state: *mut ffi::lua_State, api: &Api, dom_state: &State, ids: &[InstanceId]) -> Out {
    unsafe {
        api.charge(ids.len() as f64 * crate::cost::LISTED);
        crate::boundary::add_cost(ids.len() as f64 * crate::cost::LISTED);
        ffi::lua_rawgeti_(state, REGISTRY, api.refs.instances);
        let cache = ffi::lua_gettop(state);
        ffi::lua_createtable(state, ids.len() as c_int, 0);
        for (index, &child) in ids.iter().enumerate() {
            push_instance_with(state, api, Some(dom_state), child, cache);
            ffi::lua_rawseti_(state, -2, index as c_int + 1);
        }
        ffi::lua_remove(state, cache);
        Out::Ret(1)
    }
}

fn class_name_is(engine: &Engine, class: ClassId, wanted: Option<&[u8]>) -> bool {
    wanted == Some(engine.reflection.class(class).name.as_bytes())
}

fn is_a_bytes(engine: &Engine, class: ClassId, wanted: Option<&[u8]>) -> bool {
    match wanted.and_then(|w| std::str::from_utf8(w).ok()) {
        Some(wanted) => engine.reflection.is_a(class, wanted),
        None => false,
    }
}

/// A base method's string parameter (stack index 2) as the inline call reads it, as a client casts it (services::strings): a string
/// as it is, a number as its `%.20g` text (convert::cast_number_text, which calls nothing in the VM, so the call keeps its price),
/// nil "Argument 1 missing or nil"; any other value is the behaviour's (Out::General), which warns and casts it.
unsafe fn param_text<'a>(state: *mut ffi::lua_State) -> Result<std::borrow::Cow<'a, [u8]>, Out> {
    unsafe {
        match ffi::lua_type(state, 2) {
            ffi::LUA_TSTRING => Ok(std::borrow::Cow::Borrowed(arg_bytes(state, 2).unwrap_or_default())),
            ffi::LUA_TNUMBER => {
                let number = ffi::lua_tonumberx(state, 2, std::ptr::null_mut());
                Ok(std::borrow::Cow::Owned(super::convert::cast_number_text(number).into_bytes()))
            }
            kind if kind <= ffi::LUA_TNIL => Err(Out::Raise("Argument 1 missing or nil".into(), 0)),
            _ => Err(Out::General),
        }
    }
}

/// The base Instance methods inline (same semantics as lua/instance.rs install_base).
unsafe fn base_call(state: *mut ffi::lua_State, api: &Api, engine: &Engine, id: InstanceId, class: ClassId, base: Base) -> Out {
    unsafe {
        match base {
            Base::FindFirstChild => {
                let name = match param_text(state) {
                    Ok(name) => name,
                    Err(out) => return out,
                };
                let recursive = ffi::lua_toboolean(state, 3) != 0;
                let hidden = crate::services::studio_view::hidden_from(engine, state);
                if !recursive && hidden.is_none() {
                    let dom_state = engine.state.borrow();
                    if !linstance::needs_materialize(&dom_state, id) {
                        let (found, looked) = dom_state.dom.find_child_counting(id, &name);
                        match found {
                            Some(child) if dom_state.dom.at(child).flags & (flags::BUNDLE_ROOT | flags::STUDIO_ONLY) == 0 => {
                                let seconds = looked.saturating_sub(1) as f64 * crate::cost::FIND_CHILD;
                                if seconds > 0.0 {
                                    api.charge(seconds);
                                    crate::boundary::add_cost(seconds);
                                }
                                push_instance(state, api, Some(&dom_state), child);
                                return Out::Ret(1);
                            }
                            None => {
                                #[cfg(feature = "bundles")]
                                let has_aliases = dom_state.project.model_assets.has_aliases();
                                #[cfg(not(feature = "bundles"))]
                                let has_aliases = false;
                                if !has_aliases {
                                    let seconds = looked.saturating_sub(1) as f64 * crate::cost::FIND_CHILD;
                                    if seconds > 0.0 {
                                        api.charge(seconds);
                                        crate::boundary::add_cost(seconds);
                                    }
                                    ffi::lua_pushnil(state);
                                    return Out::Ret(1);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                let mut looked = 0;
                let found = linstance::find_first_child_counting(engine, id, Some(&name), recursive, &mut looked, hidden.as_deref());
                linstance::charge_find(engine, looked, recursive);
                push_optional_instance(state, api, engine, found)
            }
            Base::IsA => {
                let wanted = match param_text(state) {
                    Ok(wanted) => wanted,
                    Err(out) => return out,
                };
                ffi::lua_pushboolean(state, is_a_bytes(engine, class, Some(&wanted)) as c_int);
                Out::Ret(1)
            }
            Base::GetChildren => {
                materialize(engine, id);
                // (the services Studio's own code made, which game code does not list: services/studio_view.rs; not kept)
                if let Some(hidden) = crate::services::studio_view::hidden_from(engine, state) {
                    let dom_state = engine.state.borrow();
                    let children: Vec<InstanceId> = dom_state.dom.at(id).children.iter().copied().filter(|child| !hidden.contains(child)).collect();
                    api.charge(children.len() as f64 * crate::cost::LISTED);
                    crate::boundary::add_cost(children.len() as f64 * crate::cost::LISTED);
                    return push_instance_list(state, api, &dom_state, &children);
                }
                let dom_state = engine.state.borrow();
                let instance = dom_state.dom.at(id);
                let key = (id, CHILDREN_KEY);
                let cached = match api.values.borrow().map.get(&key) {
                    Some(&(version, slot)) if version == instance.child_version => Some(slot),
                    _ => None,
                };
                if let Some(slot) = cached {
                    api.charge(instance.children.len() as f64 * crate::cost::LISTED);
                    crate::boundary::add_cost(instance.children.len() as f64 * crate::cost::LISTED);
                    ffi::lua_rawgeti_(state, REGISTRY, api.refs.values);
                    ffi::lua_rawgeti_(state, -1, slot);
                    lua_clonetable(state, -1);
                    return Out::Ret(1);
                }
                push_instance_list(state, api, &dom_state, instance.children.slice());
                // Children lists of instances in the DataModel are kept (their children are
                // anchored anyway) and cloned while the list is unchanged
                if !instance.children.is_empty() && rooted(&dom_state, id, dom_state.collection.game) {
                    let slot = api.value_slot(key, instance.child_version);
                    ffi::lua_rawgeti_(state, REGISTRY, api.refs.values);
                    ffi::lua_pushvalue(state, -2);
                    ffi::lua_rawseti_(state, -2, slot);
                    ffi::lua_pop(state, 1);
                    lua_clonetable(state, -1);
                }
                Out::Ret(1)
            }
            Base::GetDescendants => {
                if linstance::needs_materialize_deep(&engine.state.borrow(), id) {
                    crate::project::materialize_deep(engine, id);
                }
                let mut descendants = engine.state.borrow().dom.descendants(id);
                if let Some(hidden) = crate::services::studio_view::hidden_from(engine, state) {
                    crate::services::studio_view::without(engine, &mut descendants, &hidden);
                }
                let dom_state = engine.state.borrow();
                // (the frame's first GetDescendants runs its code cold: cost.rs Path::Descendants)
                let first = {
                    let mut touched = api.touched.borrow_mut();
                    touched.count(|ops| ops.queries += 1);
                    touched.first_path(crate::cost::Path::Descendants)
                };
                if first > 0.0 {
                    api.charge(first);
                    crate::boundary::add_cost(first);
                }
                push_instance_list(state, api, &dom_state, &descendants)
            }
            Base::FindFirstChildOfClass => {
                let wanted = match param_text(state) {
                    Ok(wanted) => wanted,
                    Err(out) => return out,
                };
                let wanted = Some(&*wanted);
                materialize(engine, id);
                let hidden = crate::services::studio_view::hidden_from(engine, state);
                let found = linstance::find_child_where(engine, id, hidden.as_deref(), |dom_state, child| class_name_is(engine, dom_state.dom.at(child).class, wanted));
                push_optional_instance(state, api, engine, found)
            }
            Base::FindFirstChildWhichIsA => {
                let wanted = match param_text(state) {
                    Ok(wanted) => wanted,
                    Err(out) => return out,
                };
                let hidden = crate::services::studio_view::hidden_from(engine, state);
                let found = find_first_child_which_is_a(engine, id, Some(&wanted), ffi::lua_toboolean(state, 3) != 0, hidden.as_deref());
                push_optional_instance(state, api, engine, found)
            }
            Base::FindFirstAncestor => {
                let wanted = match param_text(state) {
                    Ok(wanted) => wanted,
                    Err(out) => return out,
                };
                let wanted = Some(&*wanted);
                let (found, steps) = {
                    let dom_state = engine.state.borrow();
                    let mut current = dom_state.dom.at(id).parent;
                    let mut steps = 0;
                    while let Some(node) = current {
                        steps += 1;
                        if wanted == Some(dom_state.dom.at(node).name.as_bytes()) {
                            break;
                        }
                        current = dom_state.dom.at(node).parent;
                    }
                    (current, steps)
                };
                linstance::charge_ancestors(engine, steps);
                push_optional_instance(state, api, engine, found)
            }
            Base::FindFirstAncestorOfClass => {
                let wanted = match param_text(state) {
                    Ok(wanted) => wanted,
                    Err(out) => return out,
                };
                let wanted = Some(&*wanted);
                let (found, steps) = {
                    let dom_state = engine.state.borrow();
                    let mut current = dom_state.dom.at(id).parent;
                    let mut steps = 0;
                    while let Some(node) = current {
                        steps += 1;
                        if class_name_is(engine, dom_state.dom.at(node).class, wanted) {
                            break;
                        }
                        current = dom_state.dom.at(node).parent;
                    }
                    (current, steps)
                };
                linstance::charge_ancestors(engine, steps);
                push_optional_instance(state, api, engine, found)
            }
            Base::FindFirstAncestorWhichIsA => {
                let wanted = match param_text(state) {
                    Ok(wanted) => wanted,
                    Err(out) => return out,
                };
                let wanted = Some(&*wanted);
                let (found, steps) = {
                    let dom_state = engine.state.borrow();
                    let mut current = dom_state.dom.at(id).parent;
                    let mut steps = 0;
                    while let Some(node) = current {
                        steps += 1;
                        if is_a_bytes(engine, dom_state.dom.at(node).class, wanted) {
                            break;
                        }
                        current = dom_state.dom.at(node).parent;
                    }
                    (current, steps)
                };
                linstance::charge_ancestors(engine, steps);
                push_optional_instance(state, api, engine, found)
            }
            Base::IsDescendantOf => {
                let result = match arg_instance(state, 2) {
                    Some(ancestor) => linstance::descendant_of(engine, id, ancestor),
                    // (every instance is a descendant of nil, as in Roblox; no argument and other values: lua/instance.rs
                    // object_arg)
                    None if ffi::lua_type(state, 2) == ffi::LUA_TNIL => true,
                    None => return Out::General,
                };
                ffi::lua_pushboolean(state, result as c_int);
                Out::Ret(1)
            }
            Base::IsAncestorOf => {
                let result = match arg_instance(state, 2) {
                    Some(descendant) => linstance::descendant_of(engine, descendant, id),
                    None if ffi::lua_type(state, 2) == ffi::LUA_TNIL => false,
                    None => return Out::General,
                };
                ffi::lua_pushboolean(state, result as c_int);
                Out::Ret(1)
            }
            Base::GetPropertyChangedSignal => {
                // (the behaviour charges PROPERTY_SIGNAL where this path leaves the call to it)
                let Some(name) = arg_bytes(state, 2).and_then(|b| engine.reflection.name_id_bytes(b)) else {
                    return Out::General;
                };
                if !matches!(engine.resolve_member(class, name), Resolved::Property { .. }) {
                    return Out::General;
                }
                let signal = core::property_signal(&mut engine.state.borrow_mut(), &engine.reflection, id, name);
                ffi::lua_rawgeti_(state, REGISTRY, api.refs.signals);
                if ffi::lua_rawgeti_(state, -1, signal as c_int + 1) == ffi::LUA_TNIL {
                    ffi::lua_pop(state, 2);
                    return Out::General;
                }
                api.charge(crate::cost::PROPERTY_SIGNAL);
                Out::Ret(1)
            }
            Base::GetAttribute => {
                // (a number names the attribute of its text, as SetAttribute takes it, and any other value but a string is cast or
                // raises: the behaviour)
                let Some(name) = arg_bytes(state, 2) else { return Out::General };
                let dom_state = engine.state.borrow();
                let value = dom_state.dom.at(id).attribute(name);
                match value {
                    None | Some(Value::Nil | Value::Bool(_) | Value::Number(_) | Value::String(_)) => {
                        push_value(state, api, &dom_state, id, 0, value);
                        Out::Ret(1)
                    }
                    Some(_) => Out::General,
                }
            }
            Base::SetAttribute => {
                // Primitive values under a string name (others: typeof checks, coercion)
                let Some(name) = arg_bytes(state, 2) else { return Out::General };
                // (a name Roblox refuses raises in the behaviour: lua/instance.rs attribute_name_error)
                if linstance::attribute_name_error(name).is_some() {
                    return Out::General;
                }
                let value = match ffi::lua_type(state, 3) {
                    ffi::LUA_TNIL | ffi::LUA_TNONE => Value::Nil,
                    ffi::LUA_TBOOLEAN => Value::Bool(ffi::lua_toboolean(state, 3) != 0),
                    ffi::LUA_TNUMBER => Value::Number(ffi::lua_tonumberx(state, 3, std::ptr::null_mut())),
                    ffi::LUA_TSTRING => Value::String(Str::new(arg_bytes(state, 3).unwrap_or_default())),
                    _ => return Out::General,
                };
                linstance::set_attribute_bytes(engine, id, name, value);
                Out::Ret(0)
            }
            Base::FireBindable => {
                // Primitive and instance arguments (others: the behaviour's from_lua conversion)
                let count = ffi::lua_gettop(state);
                let mut arguments = Vec::with_capacity(count.max(1) as usize - 1);
                for index in 2..=count {
                    arguments.push(match ffi::lua_type(state, index) {
                        ffi::LUA_TNIL => Value::Nil,
                        ffi::LUA_TBOOLEAN => Value::Bool(ffi::lua_toboolean(state, index) != 0),
                        ffi::LUA_TNUMBER => Value::Number(ffi::lua_tonumberx(state, index, std::ptr::null_mut())),
                        ffi::LUA_TSTRING => Value::String(Str::new(arg_bytes(state, index).unwrap_or_default())),
                        ffi::LUA_TUSERDATA => match arg_instance(state, index) {
                            Some(target) => Value::Instance(target),
                            None => return Out::General,
                        },
                        _ => return Out::General,
                    });
                }
                // (what the arguments' copy costs: lua/bindable.rs fire_price)
                let price = super::bindable::fire_price(&arguments);
                if price > 0.0 {
                    api.charge(price);
                    crate::boundary::add_cost(price);
                }
                core::fire_event_measured(&mut engine.state.borrow_mut(), id, K::Event as NameId, arguments, crate::cost::SignalKind::Bindable);
                Out::Ret(0)
            }
            Base::FireServer => {
                // Fast inline path for loopback client RemoteEvent:FireServer (primitives, vectors, buffers, pure tables, instances)
                use crate::loopback::{Side, bridge::Msg, copier, wire::Wire};
                let count = ffi::lua_gettop(state);
                let args: Box<[Wire]> = if count <= 1 {
                    Box::default()
                } else {
                    let mut tally = super::bindable::Tally::default();
                    let mut vec = Vec::with_capacity(count as usize - 1);
                    for index in 2..=count {
                        let kind = ffi::lua_type(state, index);
                        let wire = match kind {
                            ffi::LUA_TNIL => {
                                if tally.add(0).is_err() {
                                    return Out::General;
                                }
                                Wire::Nil
                            }
                            ffi::LUA_TBOOLEAN => {
                                if tally.add(0).is_err() {
                                    return Out::General;
                                }
                                Wire::Bool(ffi::lua_toboolean(state, index) != 0)
                            }
                            ffi::LUA_TNUMBER => {
                                if tally.add(0).is_err() {
                                    return Out::General;
                                }
                                let n = ffi::lua_tonumberx(state, index, std::ptr::null_mut());
                                Wire::Number(if n != 0.0 && n.is_finite() && n.abs() < f64::MIN_POSITIVE { 0.0 } else { n })
                            }
                            ffi::LUA_TSTRING => {
                                let bytes = arg_bytes(state, index).unwrap_or_default();
                                if tally.add(bytes.len()).is_err() {
                                    return Out::General;
                                }
                                Wire::String(Str::new(bytes))
                            }
                            ffi::LUA_TVECTOR => {
                                if tally.add(0).is_err() {
                                    return Out::General;
                                }
                                let v = ffi::lua_tovector(state, index);
                                Wire::Vector([*v, *v.add(1), *v.add(2)])
                            }
                            ffi::LUA_TBUFFER => {
                                let mut length = 0usize;
                                let data = ffi::lua_tobuffer(state, index, &mut length) as *const u8;
                                if tally.add(length).is_err() {
                                    return Out::General;
                                }
                                Wire::Buffer(std::rc::Rc::from(std::slice::from_raw_parts(data, length)))
                            }
                            ffi::LUA_TTABLE => {
                                if tally.add(0).is_err() {
                                    return Out::General;
                                }
                                match copier::try_capture_table_on_stack(state, index, count as usize, &mut tally) {
                                    Some(wire) => wire,
                                    None => return Out::General,
                                }
                            }
                            ffi::LUA_TUSERDATA => match arg_instance(state, index) {
                                Some(target) => {
                                    if tally.add(0).is_err() {
                                        return Out::General;
                                    }
                                    Wire::Instance(target)
                                }
                                None => return Out::General,
                            },
                            _ => return Out::General,
                        };
                        vec.push(wire);
                    }
                    vec.into_boxed_slice()
                };
                let (parentless, lazy_pending, has_bundle_root) = {
                    let dom_state = engine.state.borrow();
                    let inst = dom_state.dom.at(id);
                    let has_bundle_root = args.iter().any(|arg| {
                        matches!(arg, Wire::Instance(target) if dom_state.dom.get(*target).is_some_and(|i| i.has(flags::BUNDLE_ROOT)))
                    });
                    (inst.parent.is_none(), inst.has(flags::LAZY_PENDING), has_bundle_root)
                };
                if lazy_pending || has_bundle_root {
                    return Out::General;
                }
                if parentless {
                    return Out::Ret(0);
                }
                let ep_ref = engine.loopback.borrow();
                let Some(ep) = ep_ref.as_ref() else { return Out::General };
                if ep.side != Side::Client || ep.has_lazy.get() {
                    return Out::General;
                }
                ep.bridge.send(Side::Client, Msg::Event { remote: id, args });
                Out::Ret(0)
            }
            Base::GetFullName => {
                let name = linstance::full_name(engine, id);
                push_bytes(state, name.as_bytes());
                Out::Ret(1)
            }
            Base::WaitForChild => {
                let Some(name) = arg_bytes(state, 2) else { return Out::General };
                // (a timeout of 0 or less raises before the lookup: instance.rs wait_for_child)
                if ffi::lua_type(state, 3) == ffi::LUA_TNUMBER {
                    let timeout = ffi::lua_tonumberx(state, 3, std::ptr::null_mut());
                    if timeout <= 0.0 || timeout.is_nan() {
                        return Out::General;
                    }
                }
                match find_first_child(engine, id, Some(name), false) {
                    Some(child) => push_optional_instance(state, api, engine, Some(child)),
                    None => Out::General,
                }
            }
            Base::HasTag => {
                let tag = match param_text(state) {
                    Ok(tag) => tag,
                    Err(out) => return out,
                };
                let dom_state = engine.state.borrow();
                let inst = dom_state.dom.at(id);
                let has = inst.has_cold() && inst.cold().tags.iter().any(|t| t.as_bytes() == &*tag);
                ffi::lua_pushboolean(state, has as c_int);
                Out::Ret(1)
            }
        }
    }
}

// Other engine userdata: methods from a table

/// Dispatches a `__namecall` in the current C frame against upvalue tables `(methods_idx, type_idx, props_idx)`.
/// Keeping dispatch in the same C frame ensures `luaL_where(L, 1)` sees the calling script line on errors.
pub(super) unsafe fn dispatch_table_namecall(
    state: *mut ffi::lua_State,
    methods_idx: c_int,
    type_idx: c_int,
    props_idx: c_int,
) -> c_int {
    unsafe {
        let key = ffi::lua_namecallatom(state, std::ptr::null_mut());
        if key.is_null() {
            raise(state, "invalid namecall".into(), 0)
        }
        ffi::lua_pushstring_(state, key);
        if ffi::lua_rawget(state, methods_idx) == ffi::LUA_TFUNCTION {
            ffi::lua_insert(state, 1);
            let count = ffi::lua_gettop(state) - 1;
            ffi::lua_call(state, count, ffi::LUA_MULTRET);
            if ffi::lua_status(state) != ffi::LUA_OK {
                return -1;
            }
            return namecall_finish(state, None);
        }
        ffi::lua_pop(state, 1);
        let name = std::ffi::CStr::from_ptr(key).to_string_lossy().into_owned();
        ffi::lua_pushstring_(state, key);
        let (message, level) = if ffi::lua_rawget(state, props_idx) == ffi::LUA_TSTRING {
            (format!("attempt to call a {} value", arg_bytes(state, -1).map(String::from_utf8_lossy).unwrap_or_default()), 1)
        } else {
            // (a member error: Roblox raises it without the script's position)
            let type_name = arg_bytes(state, type_idx).map(String::from_utf8_lossy).unwrap_or_default();
            (format!("{name} is not a valid member of {type_name}"), 0)
        };
        drop(name);
        ffi::lua_pop(state, 1);
        raise(state, message, level)
    }
}

/// `__namecall` of engine userdata whose members are methods in a table (RBXScriptSignal,
/// RBXScriptConnection). Upvalues: 1 = methods (name -> function; protocol results are checked),
/// 2 = the type name, 3 = properties (name -> the Luau type name of its value).
unsafe extern "C-unwind" fn table_namecall(state: *mut ffi::lua_State) -> c_int {
    unsafe { dispatch_table_namecall(state, ffi::lua_upvalueindex(1), ffi::lua_upvalueindex(2), ffi::lua_upvalueindex(3)) }
}

/// Gives the metatable of `sample`'s type a table-dispatched `__namecall` (see `table_namecall`).
pub fn set_table_namecall(lua: &Lua, sample: &LuaAnyUserData, methods: LuaTable, type_name: &str, properties: LuaTable) -> LuaResult<()> {
    unsafe {
        lua.exec_raw::<()>((sample, methods, type_name, properties), |state| {
            // stack: sample, methods, type name, properties
            if ffi::lua_getmetatable(state, 1) != 0 {
                ffi::lua_pushvalue(state, 2);
                ffi::lua_pushvalue(state, 3);
                ffi::lua_pushvalue(state, 4);
                ffi::lua_pushcclosurek(state, table_namecall, c"__namecall".as_ptr(), 3, Some(namecall_continue));
                ffi::lua_setfield(state, -2, c"__namecall".as_ptr());
                ffi::lua_pop(state, 1);
            }
        })
    }
}

// typeof

unsafe extern "C-unwind" {
    fn lua_clonetable(state: *mut ffi::lua_State, index: c_int);
    fn lua_settypeofnames(state: *mut ffi::lua_State, index: c_int, vectorname: *const c_char);
}

const UTAG_PROXY: c_int = ffi::LUA_UTAG_LIMIT + 1;

/// `typeof` (prelude.luau Typeof): a registered table / proxy type, Vector3 for native vectors,
/// else Luau's typeof (a userdata's `__type`, except for newproxy proxies). Upvalues: the registry,
/// "Instance".
unsafe extern "C-unwind" fn typeof_c(state: *mut ffi::lua_State) -> c_int {
    unsafe {
        // `typeof()` raises "missing argument #1", as type() does, at the line that called it, none from pcall(typeof) (measured
        // in a playing client, Studio 0.744: tools/parity/probes/values.luau, and 0.747: engine_functions.luau)
        if ffi::lua_gettop(state) == 0 {
            raise(state, "missing argument #1".into(), 1);
        }
        ffi::lua_settop(state, 1);
        let kind = ffi::lua_type(state, 1);
        if kind == ffi::LUA_TUSERDATA && ffi::lua_userdatatag(state, 1) == INSTANCE_TAG {
            ffi::lua_pushvalue(state, ffi::lua_upvalueindex(2));
            return 1;
        }
        if kind == ffi::LUA_TUSERDATA || kind == ffi::LUA_TTABLE {
            ffi::lua_pushvalue(state, 1);
            if ffi::lua_rawget(state, ffi::lua_upvalueindex(1)) == ffi::LUA_TSTRING {
                return 1;
            }
            ffi::lua_pop(state, 1);
            if kind == ffi::LUA_TUSERDATA && ffi::lua_userdatatag(state, 1) != UTAG_PROXY {
                if ffi::luaL_getmetafield(state, 1, c"__type".as_ptr()) == ffi::LUA_TSTRING {
                    return 1;
                }
                ffi::lua_settop(state, 1);
            }
        }
        if kind == ffi::LUA_TVECTOR {
            push_bytes(state, b"Vector3");
            return 1;
        }
        ffi::lua_pushstring_(state, ffi::lua_typename(state, kind.max(ffi::LUA_TNIL)));
        1
    }
}

/// [`typeof_c`] as the `typeof` global; the VM's builtin typeof, which a script's `typeof(x)` calls directly in a safe
/// environment (a fast call, as in Roblox), is given the same names: the registry, and Vector3 for vectors (Instances and the
/// engine's other userdata carry their `__type`)
pub fn typeof_function(lua: &Lua, registry: LuaTable) -> LuaResult<LuaFunction> {
    unsafe {
        lua.exec_raw((registry, "Instance"), |state| {
            lua_settypeofnames(state, -2, c"Vector3".as_ptr());
            ffi::lua_pushcclosurek(state, typeof_c, c"typeof".as_ptr(), 2, None);
        })
    }
}

// __tostring

unsafe extern "C-unwind" fn meta_tostring(state: *mut ffi::lua_State) -> c_int {
    let out = guard(|| unsafe {
        let Some((api, id)) = this(state) else { return Out::Raise("invalid Instance".into(), 0) };
        let engine = api.engine();
        let dom_state = engine.state.borrow();
        push_bytes(state, dom_state.dom.at(id).name.as_bytes());
        Out::Ret(1)
    });
    match out {
        Out::Ret(count) => count,
        Out::Raise(message, level) => unsafe { raise(state, message, level) },
        _ => 0,
    }
}

// Anchoring and collection

unsafe fn sync_if_moved(state: *mut ffi::lua_State, api: &Api) {
    if api.moved.borrow().is_empty() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe { sync(state, api) }));
}

thread_local! {
    static SYNC_MOVED: RefCell<Vec<Moved>> = const { RefCell::new(Vec::new()) };
    static SYNC_WALK: RefCell<Vec<InstanceId>> = const { RefCell::new(Vec::new()) };
}

/// Applies queued parent changes to the anchor table: userdata of instances that entered the
/// DataModel are anchored, those that left it are released (and their roots become collection
/// candidates).
unsafe fn sync(state: *mut ffi::lua_State, api: &Api) {
    unsafe {
        if api.moved.borrow().is_empty() {
            return;
        }
        let engine = api.engine();
        let Ok(dom_state) = engine.state.try_borrow() else {
            return;
        };
        let game = dom_state.collection.game;
        SYNC_MOVED.with(|moved_cell| {
            let mut moved_guard = moved_cell.try_borrow_mut();
            let mut fallback_moved = Vec::new();
            let moved: &mut Vec<Moved> = match &mut moved_guard {
                Ok(vec) => vec,
                Err(_) => &mut fallback_moved,
            };
            moved.clear();
            {
                let mut src = api.moved.borrow_mut();
                moved.extend_from_slice(&src);
                src.clear();
            }
            SYNC_WALK.with(|walk_cell| {
                let mut walk_guard = walk_cell.try_borrow_mut();
                let mut fallback_walk = Vec::new();
                let walk: &mut Vec<InstanceId> = match &mut walk_guard {
                    Ok(vec) => vec,
                    Err(_) => &mut fallback_walk,
                };
                for &entry in moved.iter() {
                    if dom_state.dom.get(entry.id).is_none() {
                        continue;
                    }
                    if entry.unparented && dom_state.dom.at(entry.id).parent.is_none() {
                        api.gc.borrow_mut().orphans.push(entry.id);
                    }
                    let in_game = rooted(&dom_state, entry.id, game);
                    let drop_children = entry.subtree && !in_game && !api.values.borrow().map.is_empty();
                    let mut freed_slots: Vec<c_int> = Vec::new();
                    walk.clear();
                    walk.push(entry.id);
                    let mut gc = Some(api.gc.borrow_mut());
                    while let Some(node) = walk.pop() {
                        if entry.subtree {
                            let children = &dom_state.dom.at(node).children;
                            if !children.is_empty() {
                                walk.extend(children.iter().rev().copied());
                            }
                        }
                        if drop_children {
                            let mut cache = api.values.borrow_mut();
                            if let Some((_, slot)) = cache.map.remove(&(node, CHILDREN_KEY)) {
                                cache.free.push(slot);
                                freed_slots.push(slot);
                            }
                        }
                        let index = node.index as usize;
                        let gc_ref = gc.get_or_insert_with(|| api.gc.borrow_mut());
                        if gc_ref.live.get(index).copied().unwrap_or(0) == 0
                            || gc_ref.anchored.get(index).copied().unwrap_or(false) == in_game
                        {
                            continue;
                        }
                        drop(gc.take());
                        let slot = node.index as c_int + 1;
                        ffi::lua_rawgeti_(state, REGISTRY, api.refs.anchors);
                        if in_game {
                            ffi::lua_rawgeti_(state, REGISTRY, api.refs.instances);
                            ffi::lua_rawgeti_(state, -1, slot);
                            ffi::lua_remove(state, -2);
                            if ffi::lua_type(state, -1) != ffi::LUA_TUSERDATA {
                                ffi::lua_pop(state, 2);
                                continue;
                            }
                        } else {
                            ffi::lua_pushnil(state);
                        }
                        ffi::lua_rawseti_(state, -2, slot);
                        ffi::lua_pop(state, 1);
                        api.gc.borrow_mut().anchored[index] = in_game;
                    }
                    drop(gc);
                    if !freed_slots.is_empty() {
                        ffi::lua_rawgeti_(state, REGISTRY, api.refs.values);
                        for slot in freed_slots {
                            ffi::lua_pushnil(state);
                            ffi::lua_rawseti_(state, -2, slot);
                        }
                        ffi::lua_pop(state, 1);
                    }
                }
                walk.clear();
                if walk.capacity() > 4096 {
                    walk.shrink_to(4096);
                }
            });
            moved.clear();
            if moved.capacity() > 4096 {
                moved.shrink_to(4096);
            }
        });
    }
}

/// Frames between looks at the trees a property or queued work kept (a tween that ends, an ObjectValue that is
/// cleared): about two seconds at 60 fps.
const KEPT_RECHECK_FRAMES: u32 = 120;

/// Collects when enough garbage candidates piled up (called once per rendered frame).
pub fn collect_if_due(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<()> {
    let Some(api) = api(engine) else { return Ok(()) };
    let due = {
        let mut gc = api.gc.borrow_mut();
        gc.frames += 1;
        let unpinned = engine.state.try_borrow().map_or(0, |state| state.dom.unpinned_len());
        let pending = gc.dead.len() + gc.orphans.len() + api.moved.borrow().len() + unpinned;
        pending >= 512 || (pending > 0 && gc.frames >= 30) || (!gc.kept.is_empty() && gc.frames >= KEPT_RECHECK_FRAMES)
    };
    if due {
        collect(lua, engine)?;
    }
    Ok(())
}

/// Drops cached GetChildren lists that are out of date (they would keep removed children's
/// userdata alive).
fn prune_children_lists(api: &Api, engine: &Engine) -> LuaResult<()> {
    let stale: Vec<c_int> = {
        let state = engine.state.borrow();
        let mut cache = api.values.borrow_mut();
        let mut stale = Vec::new();
        cache.map.retain(|&(id, name), &mut (version, slot)| {
            if name != CHILDREN_KEY {
                return true;
            }
            let current = state.dom.get(id).is_some_and(|i| i.child_version == version);
            if !current {
                stale.push(slot);
            }
            current
        });
        cache.free.extend(stale.iter().copied());
        stale
    };
    for slot in stale {
        api.values_table.raw_set(slot, LuaValue::Nil)?;
    }
    Ok(())
}

/// Frees unreachable instances: parentless subtrees (not the DataModel, not pinned, not
/// Studio-only placeholders) none of whose instances has a Luau userdata or is referenced by
/// another instance's property or by queued work. Must run where no engine borrow is held.
pub fn collect(lua: &Lua, engine: &Engine) -> LuaResult<usize> {
    let Some(api) = api(engine) else { return Ok(0) };
    if !api.moved.borrow().is_empty() {
        unsafe { lua.exec_raw::<()>((), |state| sync(state, &api))? };
    }
    prune_children_lists(&api, engine)?;
    super::types::apply_pending_pins(engine);
    let (dead, orphans) = {
        let mut gc = api.gc.borrow_mut();
        gc.frames = 0;
        let kept = std::mem::take(&mut gc.kept);
        let mut orphans = std::mem::take(&mut gc.orphans);
        orphans.extend(kept);
        orphans.extend(engine.state.borrow_mut().dom.take_unpinned());
        (std::mem::take(&mut gc.dead), orphans)
    };
    if dead.is_empty() && orphans.is_empty() {
        return Ok(0);
    }
    let freed = {
        let hooks = engine.hooks.borrow();
        let mut state = engine.state.borrow_mut();
        let garbage = find_garbage(engine, &api, &state, &dead, &orphans);
        for &id in &garbage {
            core::disconnect_all(&mut state, id);
            for hook in &hooks.instance_freed {
                hook(&mut state, id);
            }
        }
        let mut signals = Vec::new();
        for &id in &garbage {
            if let Some(instance) = state.dom.free(id) {
                if let Some(instance_signals) = &instance.cold().signals {
                    signals.extend(instance_signals.all());
                }
            }
        }
        // (their slots are reused; a script still holding one of these signals holds a dead one)
        for &signal in &signals {
            state.signals.free(signal);
        }
        // (with the signals the hooks freed)
        (garbage, state.signals.take_freed())
    };
    let (garbage, signals) = freed;
    forget(&api, engine, &garbage, &signals)?;
    Ok(garbage.len())
}

fn find_garbage(engine: &Engine, api: &Api, state: &State, dead: &[u32], orphans: &[InstanceId]) -> Vec<InstanceId> {
    let game = state.collection.game;
    let mut starts: Vec<InstanceId> = orphans.to_vec();
    starts.extend(dead.iter().filter_map(|&index| state.dom.id_at_slot(index)));
    // Candidate roots: parentless, not the DataModel. (A walk up stops at an instance an earlier
    // walk passed: its root is already listed or skipped. Thousands of userdata die together, most
    // of them siblings.)
    let mut roots: Vec<InstanceId> = Vec::new();
    let mut seen_roots: FxHashSet<InstanceId> = FxHashSet::default();
    let mut walked: FxHashSet<u32> = FxHashSet::default();
    for start in starts {
        if state.dom.get(start).is_none() {
            continue;
        }
        let mut root = start;
        let mut known = !walked.insert(root.index);
        while !known {
            match state.dom.at(root).parent {
                Some(parent) => {
                    root = parent;
                    known = !walked.insert(root.index);
                }
                None => break,
            }
        }
        if known || Some(root) == game || !seen_roots.insert(root) {
            continue;
        }
        roots.push(root);
    }
    // Subtrees without userdata, pins or Studio-only placeholders. A subtree is looked at again
    // whenever one of its userdata dies; a tree a script keeps (a removed UI whose connections
    // still reference it) is held by the same instances every time, so the one that held it last
    // time is asked first, and a walk stops at the first holder.
    let mut candidate_root: FxHashMap<InstanceId, InstanceId> = FxHashMap::default();
    let mut subtrees: FxHashMap<InstanceId, Vec<InstanceId>> = FxHashMap::default();
    let mut holders = std::mem::take(&mut api.gc.borrow_mut().holders);
    {
        let gc = api.gc.borrow();
        let holds = |node: InstanceId| {
            gc.live.get(node.index as usize).is_some_and(|&n| n > 0)
                || state.dom.is_pinned(node)
                || state.dom.at(node).has(flags::STUDIO_ONLY)
        };
        for root in roots {
            if let Some(&holder) = holders.get(&root) {
                if state.dom.get(holder).is_some() {
                    let mut top = holder;
                    while let Some(parent) = state.dom.at(top).parent {
                        top = parent;
                    }
                    if top == root && holds(holder) {
                        continue;
                    }
                }
                holders.remove(&root);
            }
            // (the root, then its descendants depth-first: `Dom::descendants`' order)
            let mut nodes = Vec::new();
            let mut stack = vec![root];
            let mut holder = None;
            while let Some(node) = stack.pop() {
                if holds(node) {
                    holder = Some(node);
                    break;
                }
                nodes.push(node);
                stack.extend(state.dom.at(node).children.iter().rev());
            }
            if let Some(holder) = holder {
                holders.insert(root, holder);
                continue;
            }
            for &node in &nodes {
                candidate_root.insert(node, root);
            }
            subtrees.insert(root, nodes);
        }
    }
    // (holders of trees that were freed or joined another tree are dropped when their root is next
    // looked at; the map is also cut back when it outgrows the instances that could be roots)
    if holders.len() > 4096 {
        holders.retain(|root, _| state.dom.get(*root).is_some_and(|instance| instance.parent.is_none()));
    }
    api.gc.borrow_mut().holders = holders;
    if candidate_root.is_empty() {
        return Vec::new();
    }
    // References from outside keep a candidate subtree (and what it references) alive
    let mut pending: Vec<InstanceId> = Vec::new();
    let mut kept_roots: Vec<InstanceId> = Vec::new();
    let mut keep = |target: InstanceId, candidate_root: &mut FxHashMap<InstanceId, InstanceId>, pending: &mut Vec<InstanceId>| {
        if let Some(root) = candidate_root.get(&target).copied() {
            if let Some(nodes) = subtrees.remove(&root) {
                kept_roots.push(root);
                for node in &nodes {
                    candidate_root.remove(node);
                }
                pending.extend(nodes);
            }
        }
    };
    let world = engine.world();
    for id in [Some(world.game), Some(world.workspace), Some(world.camera), world.local_player, state.project.client_gui]
        .into_iter()
        .flatten()
    {
        keep(id, &mut candidate_root, &mut pending);
    }
    let mut referenced = Vec::new();
    state.sched.visit_instance_refs(&mut |id| referenced.push(id));
    crate::services::collections::visit_instance_refs(&state, &mut |id| referenced.push(id));
    for id in referenced {
        keep(id, &mut candidate_root, &mut pending);
    }
    for index in 0..state.dom.slot_count() as u32 {
        let Some(id) = state.dom.id_at_slot(index) else { continue };
        // (only instances that ever stored a reference can hold one)
        if !state.dom.at(id).has(flags::HOLDS_REFS) || candidate_root.contains_key(&id) {
            continue;
        }
        let mut targets = Vec::new();
        for (_, value) in state.dom.at(id).props.iter() {
            value.visit_instances(&mut |target| targets.push(target));
        }
        // (an attribute holding an Instance keeps it too)
        for (_, value) in state.dom.at(id).cold().attributes.iter() {
            value.visit_instances(&mut |target| targets.push(target));
        }
        for target in targets {
            keep(target, &mut candidate_root, &mut pending);
        }
    }
    while let Some(id) = pending.pop() {
        let mut targets = Vec::new();
        for (_, value) in state.dom.at(id).props.iter() {
            value.visit_instances(&mut |target| targets.push(target));
        }
        for (_, value) in state.dom.at(id).cold().attributes.iter() {
            value.visit_instances(&mut |target| targets.push(target));
        }
        for target in targets {
            keep(target, &mut candidate_root, &mut pending);
        }
    }
    // (a tree kept by a property or queued work has no userdata and no pin to signal the day that goes:
    // `collect` offers it again)
    api.gc.borrow_mut().kept = kept_roots;
    candidate_root.into_keys().collect()
}

/// Drops the Luau-side caches of freed instances (converted values, signal userdata).
fn forget(api: &Api, engine: &Engine, garbage: &[InstanceId], signals: &[u32]) -> LuaResult<()> {
    let freed: FxHashSet<InstanceId> = garbage.iter().copied().collect();
    let slots: Vec<c_int> = {
        let mut cache = api.values.borrow_mut();
        let mut slots = Vec::new();
        cache.map.retain(|(id, _), &mut (_, slot)| {
            if freed.contains(id) {
                slots.push(slot);
                false
            } else {
                true
            }
        });
        cache.free.extend(slots.iter().copied());
        slots
    };
    for slot in slots {
        api.values_table.raw_set(slot, LuaValue::Nil)?;
    }
    {
        let mut gc = api.gc.borrow_mut();
        for id in garbage {
            if let Some(anchored) = gc.anchored.get_mut(id.index as usize) {
                *anchored = false;
            }
        }
    }
    let mut refs = engine.lua.borrow_mut();
    for &signal in signals {
        if let Some(entry) = refs.signals.get_mut(signal as usize) {
            *entry = None;
        }
        api.signals.raw_set(signal as i64 + 1, LuaValue::Nil)?;
    }
    Ok(())
}

/// Entries of the converted-value cache (diagnostics and tests).
pub fn value_cache_len(engine: &Engine) -> usize {
    api(engine).map_or(0, |api| api.values.borrow().map.len())
}

/// Live userdata / anchored / pending counts (diagnostics and tests).
pub fn stats(engine: &Engine) -> (usize, usize, usize) {
    let Some(api) = api(engine) else { return (0, 0, 0) };
    let gc = api.gc.borrow();
    let live = gc.live.iter().filter(|&&n| n > 0).count();
    let anchored = gc.anchored.iter().filter(|&&a| a).count();
    (live, anchored, gc.dead.len() + gc.orphans.len())
}

/// A Luau C-API helper's stack contract, checked where checks are on (a debug build, the library's own tests): runs `body`, the
/// helper's work, and when it returns, by any return in it, checks that the stack is `pushed` slots higher than when it started (0
/// for a helper that leaves the stack as it found it). An error that unwinds out of `body` (a Luau error, an allocation failure)
/// skips the check: what the stack holds in the middle of an error is no helper's contract. Elsewhere it is `body()`.
///
/// # Safety
/// `state` must be a live thread, and stay so while `body` runs.
#[inline(always)]
#[allow(unused_variables)]
pub(crate) unsafe fn stack_checked<R>(state: *mut mlua::ffi::lua_State, pushed: c_int, body: impl FnOnce() -> R) -> R {
    #[cfg(any(debug_assertions, test))]
    // SAFETY: the caller's
    let expected = unsafe { mlua::ffi::lua_gettop(state) } + pushed;
    let result = body();
    #[cfg(any(debug_assertions, test))]
    {
        // SAFETY: the caller's
        let top = unsafe { mlua::ffi::lua_gettop(state) };
        assert_eq!(top, expected, "a Luau C-API helper left the stack at {top} slots, its contract says {expected}");
    }
    result
}

#[cfg(all(test, feature = "bundles"))]
mod tests {
    use super::*;
    use crate::{Options, RunContext, loopback, mount::ProjectSpec};

    /// `Base::FireServer` must bail to `Out::General` when any top-level instance argument carries
    /// `flags::BUNDLE_ROOT`, so `reveal_arguments` reveals the placeholder before sending.
    #[test]
    fn fire_server_reveals_bundle_root_instance_argument() {
        let options = Options { mode: "play".into(), run_context: RunContext::Loopback, local_player: true, ..Options::default() };
        let client = loopback::start(&Engine::new, &options, &ProjectSpec::default(), loopback::Spec::default(), &|_, _| {}).unwrap();
        loopback::join(&client.lua, &client.engine).unwrap();
        let (server_lua, server_engine) = client.engine.peer_server().unwrap();

        let rs_server = crate::services::get_service(&server_engine, server_engine.world().game, "ReplicatedStorage").unwrap();
        let remote_class = server_engine.reflection.class_id("RemoteEvent").unwrap();
        let folder_class = server_engine.reflection.class_id("Folder").unwrap();
        let (remote_server, target_server) = {
            let mut state = server_engine.state.borrow_mut();
            let r = core::create_named(&mut state, &server_engine.reflection, remote_class, "Ping");
            let f = core::create_named(&mut state, &server_engine.reflection, folder_class, "BundlePlaceholder");
            (r, f)
        };
        linstance::set_parent(&server_engine, remote_server, Some(rs_server)).unwrap();
        linstance::set_parent(&server_engine, target_server, Some(rs_server)).unwrap();

        // Listen on server for OnServerEvent delivery.
        let server_mod = {
            let mut state = server_engine.state.borrow_mut();
            core::create_named(&mut state, &server_engine.reflection, server_engine.reflection.class_id("ModuleScript").unwrap(), "Srv")
        };
        let srv_env = super::super::modules::environment(&server_lua, &server_engine, server_mod).unwrap();
        let srv_g: mlua::Table = srv_env.get("_G").unwrap();
        srv_env.set("Remote", instance_value(&server_lua, &server_engine, remote_server).unwrap()).unwrap();
        srv_env.set("Expected", instance_value(&server_lua, &server_engine, target_server).unwrap()).unwrap();
        server_lua
            .load(r#"
                _G.ReceivedMatch = false
                Remote.OnServerEvent:Connect(function(_player, arg)
                    if arg == Expected then
                        _G.ReceivedMatch = true
                    end
                end)
            "#)
            .set_environment(srv_env)
            .exec()
            .unwrap();

        for _ in 0..4 {
            client.step(1.0 / 60.0).unwrap();
        }
        let endpoint = client.engine.loopback().unwrap();
        let remote_client = endpoint.bridge.ids.borrow().to_client.get(remote_server).unwrap();
        let target_client = endpoint.bridge.ids.borrow().to_client.get(target_server).unwrap();

        // Prepare client script environment with both userdata handles, then mark target as BUNDLE_ROOT.
        let client_mod = {
            let mut state = client.engine.state.borrow_mut();
            core::create_named(&mut state, &client.engine.reflection, client.engine.reflection.class_id("ModuleScript").unwrap(), "Cli")
        };
        let cli_env = super::super::modules::environment(&client.lua, &client.engine, client_mod).unwrap();
        cli_env.set("Remote", instance_value(&client.lua, &client.engine, remote_client).unwrap()).unwrap();
        cli_env.set("Placeholder", instance_value(&client.lua, &client.engine, target_client).unwrap()).unwrap();

        client.engine.state.borrow_mut().dom.at_mut(target_client).set_flag(flags::BUNDLE_ROOT, true);
        assert!(client.engine.state.borrow().dom.at(target_client).has(flags::BUNDLE_ROOT));

        client
            .lua
            .load("Remote:FireServer(Placeholder)")
            .set_environment(cli_env)
            .exec()
            .unwrap();

        assert!(
            !client.engine.state.borrow().dom.at(target_client).has(flags::BUNDLE_ROOT),
            "FireServer must reveal top-level BUNDLE_ROOT instance arguments"
        );

        for _ in 0..4 {
            client.step(1.0 / 60.0).unwrap();
        }
        let received: bool = srv_g.get("ReceivedMatch").unwrap();
        assert!(received, "FireServer must still deliver the argument to OnServerEvent after revealing");
    }
}

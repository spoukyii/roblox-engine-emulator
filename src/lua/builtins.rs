//! Globals whose bodies run in their own C frame (lua/cfunction.rs [`raw`](super::cfunction::raw)): print and warn, require, and
//! coroutine.create and wrap. A client's are C functions that call script code from their frame: print calls a value's
//! `__tostring` unprotected (an error it raises reaches the script's `xpcall` handler at the raise, the `__tostring` frame first,
//! and `debug.info(3)` in it is `[C] print`; measured, Studio 0.747, a playing client and a server:
//! tools/parity/probes/engine_functions.luau), and require runs a module's chunk on a thread of its own (lua/modules.rs require_run).

use std::ffi::c_int;

use mlua::{ffi, prelude::*};

use super::cfunction::{self, Kind, extra};

/// print or warn (`kind`): each argument written as `tostring` writes it (its `__tostring` called from here), a SharedTable
/// marked first as a client marks one it writes (lua/shared_table.rs `mark_value`, through `mark`), joined by spaces and handed to
/// `output` (prelude.luau's former Stringify and Print, as they did).
pub fn output_function(lua: &Lua, kind: &'static str, output: LuaFunction, mark: LuaFunction) -> LuaResult<LuaFunction> {
    let extras = vec![LuaValue::String(lua.create_string(kind)?), LuaValue::Function(output), LuaValue::Function(mark)];
    cfunction::raw(lua, kind, Kind::Library, output_body, None, extras)
}

unsafe fn output_body(state: *mut ffi::lua_State) -> c_int {
    unsafe {
        let count = ffi::lua_gettop(state);
        ffi::luaL_checkstack(state, 2 * count + 4, c"print".as_ptr());
        for index in 1..=count {
            if index > 1 {
                ffi::lua_pushlstring_(state, c" ".as_ptr(), 1);
            }
            if ffi::lua_type(state, index) == ffi::LUA_TUSERDATA {
                ffi::lua_pushvalue(state, extra(3));
                ffi::lua_pushvalue(state, index);
                ffi::lua_call(state, 1, 0);
            }
            // (the VM's own, as tostring is: mlua-sys's luaL_tolstring is a compatibility copy of its own)
            ffi::luaL_tolstring_(state, index, std::ptr::null_mut());
        }
        if count == 0 {
            ffi::lua_pushlstring_(state, c"".as_ptr(), 0);
        } else if count > 1 {
            ffi::lua_concat(state, 2 * count - 1);
        }
        ffi::lua_pushvalue(state, extra(2));
        ffi::lua_insert(state, -2);
        ffi::lua_pushvalue(state, extra(1));
        ffi::lua_insert(state, -2);
        ffi::lua_call(state, 2, 0);
        0
    }
}

/// The scripts' require, one global function as a client's is (every script's environment reads it through its metatable,
/// lua/modules.rs environment_in): the module's value, through `begin` and `run` (lua/modules.rs require_begin and require_run,
/// as prelude.luau Require answers them). It finds the requiring script as a client does, at each call: the nearest Luau function
/// up the stack (C functions such as pcall passed over, and the engine's own Luau, which runs in the VM's globals), whose
/// environment's own `script` (read raw, as it is at the call: a `setfenv` or a write of `script` changes it) is the script a
/// path is resolved from, and whose environment's metatable says which VM's records to read (an Actor's VM: lua/vms.rs env_realm).
/// With no Luau function on the stack (`coroutine.create(require)`) a path raises; an Instance is required in the realm of the thread's
/// own script globals. Measured, a
/// 0.747 playing client and a server: tools/parity/probes/script_env.luau. A module that must load has its chunk run on a thread of
/// its own (require_run, as a client does), and one whose chunk yielded, or whose loading another thread began, is waited for (a
/// yield, then the asking again).
pub fn require_function(lua: &Lua, begin: LuaFunction, run: LuaFunction) -> LuaResult<LuaFunction> {
    let extras = vec![LuaValue::Function(begin), LuaValue::Function(run)];
    cfunction::raw(lua, "require", Kind::Library, require_body, Some(require_resume), extras)
}

/// [`require_function`] wired to `engine`'s raw API so cached `require(ModuleScript)` hits return directly from C without
/// stack walks, `RequireBegin` calls, or per-call mlua registry handles.
pub(crate) fn require_function_for(lua: &Lua, engine: &std::rc::Rc<crate::Engine>, begin: LuaFunction, run: LuaFunction) -> LuaResult<LuaFunction> {
    let api_val = match super::raw::api(engine) {
        Some(api) => LuaValue::LightUserData(mlua::LightUserData(std::rc::Rc::as_ptr(&api) as *mut std::ffi::c_void)),
        None => LuaValue::Nil,
    };
    let extras = vec![LuaValue::Function(begin), LuaValue::Function(run), api_val];
    cfunction::raw(lua, "require", Kind::Library, require_body, Some(require_resume), extras)
}

/// The field of a script environment's metatable that holds its VM's key (lua/vms.rs to_lua: true for the Studio VM, an Actor's
/// key), absent for the game VM's. Scripts never see it: the metatable is locked.
pub const VM_FIELD: &std::ffi::CStr = c"ree.vm";

/// The raw API pointer stored as `extra(3)` by [`require_function_for`], if present.
#[inline]
unsafe fn require_api<'a>(state: *mut ffi::lua_State) -> Option<&'a super::raw::Api> {
    unsafe {
        let idx = extra(3);
        if ffi::lua_type(state, idx) != ffi::LUA_TLIGHTUSERDATA {
            return None;
        }
        let ptr = ffi::lua_tolightuserdata(state, idx) as *const super::raw::Api;
        (!ptr.is_null()).then(|| &*ptr)
    }
}

unsafe extern "C-unwind" {
    // patches/luau/34-fenv-guard.patch
    fn lua_isworkexempt(state: *mut ffi::lua_State, index: c_int) -> c_int;
    fn lua_setfenvguard(guard: Option<unsafe extern "C-unwind" fn(*mut ffi::lua_State, c_int)>);
}

/// The environment of the code that calls, pushed: the nearest Luau function's on the stack that is not the engine's own (C
/// functions passed over, and the engine's own Luau, which the engine marked as it loaded it: cost.rs engine_luau,
/// lua_isworkexempt; a mark no script can set, where a script can give its function any environment, the engine's own tables
/// included). Answers whether one was found; with none, nothing is pushed.
///
/// # Safety
/// `state` must be the running thread, with room for three more values (the caller's `luaL_checkstack`).
pub(crate) unsafe fn push_calling_env(state: *mut ffi::lua_State) -> bool {
    unsafe {
        let mut debug: ffi::lua_Debug = std::mem::zeroed();
        let mut level = 1;
        while ffi::lua_getinfo(state, level, c"f".as_ptr(), &mut debug) != 0 {
            level += 1;
            if ffi::lua_iscfunction(state, -1) != 0 || lua_isworkexempt(state, -1) != 0 {
                ffi::lua_pop(state, 1);
                continue;
            }
            ffi::lua_getfenv(state, -1);
            ffi::lua_remove(state, -2);
            return true;
        }
        false
    }
}

/// The environment a require is made from, pushed: the calling code's ([`push_calling_env`]); with none on the stack (a require
/// scheduled as it is, `task.spawn(require, Module)`), the running thread's own script globals, which it has from the thread that
/// made it (nil when it has none). Answers whether a function's was found. The one rule of the cached and the uncached path alike,
/// so a require reads the same realm whoever loaded the module first.
///
/// # Safety
/// `state` must be the running thread, with room for three more values (the caller's `luaL_checkstack`).
pub(super) unsafe fn push_requiring_env(state: *mut ffi::lua_State) -> bool {
    unsafe {
        super::raw::stack_checked(state, 1, || {
            if push_calling_env(state) {
                return true;
            }
            super::vms::lua_getthreadglobals(state, state);
            false
        })
    }
}

/// The VM a require on `state` reads ([`push_requiring_env`]'s environment, by its metatable: lua/vms.rs env_realm), for the cached
/// path when Actor VMs exist and the thread is not a Studio one
pub(super) unsafe fn caller_vm_from_stack(state: *mut ffi::lua_State, game_meta: *const std::ffi::c_void) -> super::vms::Vm {
    unsafe {
        ffi::luaL_checkstack(state, 6, c"require".as_ptr());
        super::raw::stack_checked(state, 0, || {
            push_requiring_env(state);
            let (vm, _) = super::vms::env_realm(state, game_meta);
            ffi::lua_pop(state, 1);
            vm
        })
    }
}

/// Pushes the requiring script and its realm's value (see [`require_function`]): the environment's own `script` of the function
/// [`push_requiring_env`] finds, and what that environment's metatable names (lua/vms.rs env_realm: nil for the game VM, the
/// private marker for the harness's own code, an Actor's whole key, true for the Studio VM); `false` for the script when no
/// function is on the stack. A thread of the Studio VM requires from it whatever the function's environment (lua/vms.rs: its
/// trusted context, which a `setfenv` does not move).
pub(super) unsafe fn push_caller(state: *mut ffi::lua_State, api: Option<&super::raw::Api>, need_script: bool, need_private: bool) {
    unsafe {
        ffi::luaL_checkstack(state, 8, c"require".as_ptr());
        super::raw::stack_checked(state, 2, || {
            let engine = api.map(super::raw::Api::engine_ref);
            let is_studio = match engine {
                Some(engine) => super::vms::studio_thread_in(engine, state),
                None => super::vms::studio_thread(state),
            };
            // (whether the caller is the harness's own code matters for a module of the harness's own alone: lua/modules.rs
            // private_realm; its environment's metatable says it)
            let need_private = need_private && !is_studio;
            let need_vm = !is_studio && (need_private || engine.is_none_or(|engine| engine.has_actor_vm.get()));
            if !need_script && !need_vm {
                ffi::lua_pushnil(state);
                if is_studio {
                    ffi::lua_pushboolean(state, 1);
                } else {
                    ffi::lua_pushnil(state);
                }
                return;
            }
            let game_meta = engine.map_or(std::ptr::null(), |engine| engine.game_env_meta.get());
            let from_function = push_requiring_env(state);
            // (environment; then the script: its own `script` when a function's, false when none called)
            if !from_function {
                ffi::lua_pushboolean(state, 0);
            } else if need_script && ffi::lua_type(state, -1) == ffi::LUA_TTABLE {
                ffi::lua_rawgetfield(state, -1, c"script".as_ptr());
            } else {
                ffi::lua_pushnil(state);
            }
            if is_studio {
                ffi::lua_pushboolean(state, 1);
            } else if !need_vm {
                ffi::lua_pushnil(state);
            } else {
                ffi::lua_pushvalue(state, -2);
                let realm = super::vms::env_realm(state, game_meta);
                ffi::lua_pop(state, 1);
                push_realm(state, realm);
            }
            // (environment, script, realm)
            ffi::lua_remove(state, -3);
        })
    }
}

/// A realm's value as prelude.luau Require takes it (lua/modules.rs realm_of) pushed: the private marker for the harness's own code,
/// else the VM's key: nil for the game's, true for the Studio VM's, an Actor's whole key as its eight bytes (lua/vms.rs
/// actor_key_value)
unsafe fn push_realm(state: *mut ffi::lua_State, (vm, private): (super::vms::Vm, bool)) {
    unsafe {
        super::raw::stack_checked(state, 1, || match vm {
            _ if private => ffi::lua_pushlightuserdata(state, super::modules::private_marker()),
            super::vms::Vm::Game => ffi::lua_pushnil(state),
            super::vms::Vm::Studio => ffi::lua_pushboolean(state, 1),
            super::vms::Vm::Actor(key) => {
                let bytes = key.to_le_bytes();
                ffi::lua_pushlstring_(state, bytes.as_ptr().cast(), bytes.len());
            }
        })
    }
}

/// getfenv and setfenv keep the harness's own environments the harness's: the VM's own functions (lbaselib), which call this check
/// (patches/luau/34-fenv-guard.patch, lua_setfenvguard) in their own frame, after their own checks, so every other path is theirs
/// (argument errors, their messages, positions and work counts, the safe-environment marks, cold calls). At identity 2 the harness's
/// modules run in environments under a metatable of their own (lua/modules.rs environment_with; lua/vms.rs env_realm names it), by
/// which what code requires is decided; so game code never obtains one, nor gives one to a function, nor changes a harness
/// function's or thread's environment. Where getfenv would answer game code the harness's environment (of a harness function, of a
/// stack level that is one, of level 0 or a C function on the harness's thread, where a game library the harness drives reads "the
/// thread's environment": Jest's runtime does), it answers the calling code's own, which getfenv then marks unsafe as it marks any
/// answer; with no Luau function calling (a coroutine made of getfenv itself on the harness's thread) it raises `'getfenv' cannot
/// reach the harness's environment`. setfenv raises `'setfenv' cannot reach the harness's environment`. The code that calls is the
/// harness's when its environment is one of the harness's ([`push_calling_env`]: the engine's own frames passed over by their
/// mark; no fallback to the thread's globals, which a coroutine game code makes on the harness's thread inherits). The Studio VM and
/// an Actor's VM have no such environment: nothing changes there.
pub(crate) fn install_environment_guard() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: the guard follows lua_FenvGuard's contract (the patch's lua.h): it leaves the stack as it found it, but for getfenv's
    // answer, which it may replace
    ONCE.call_once(|| unsafe { lua_setfenvguard(Some(environment_guard)) });
}

/// Whether the value at `index` is one of the harness's own environments: its metatable is the one they share (lua/modules.rs
/// environment_with, kept in the registry under the private marker as under its name). Read with no string key and no allocation, so
/// the check runs in the VM's getfenv and setfenv and charges a script nothing (a string key would be interned as the script's
/// work). Leaves the stack as it was.
unsafe fn harness_env_at(state: *mut ffi::lua_State, index: c_int) -> bool {
    unsafe {
        if ffi::lua_getmetatable(state, index) == 0 {
            return false;
        }
        ffi::lua_pushlightuserdata(state, super::modules::private_marker());
        ffi::lua_rawget(state, ffi::LUA_REGISTRYINDEX);
        let private = ffi::lua_type(state, -1) == ffi::LUA_TTABLE && ffi::lua_rawequal(state, -1, -2) != 0;
        ffi::lua_pop(state, 2);
        private
    }
}

/// [`install_environment_guard`]'s check: `change` 0, getfenv's answer at the top; 1, setfenv's function below the new environment
/// at the top; 2, setfenv of level 0 (the running thread's globals), the new environment at the top
unsafe extern "C-unwind" fn environment_guard(state: *mut ffi::lua_State, change: c_int) {
    unsafe {
        ffi::luaL_checkstack(state, 6, c"fenv".as_ptr());
        if change == 0 {
            if !harness_env_at(state, -1) {
                return;
            }
            if !push_calling_env(state) {
                ffi::luaL_error(state, c"'getfenv' cannot reach the harness's environment".as_ptr());
            }
            if harness_env_at(state, -1) {
                ffi::lua_pop(state, 1);
            } else {
                // (the calling code's own, in the answer's place)
                ffi::lua_replace(state, -2);
            }
            return;
        }
        if change == 2 {
            super::vms::lua_getthreadglobals(state, state);
        } else {
            ffi::lua_getfenv(state, -2);
        }
        let target = harness_env_at(state, -1);
        ffi::lua_pop(state, 1);
        if !target && !harness_env_at(state, -1) {
            return;
        }
        let harness = push_calling_env(state) && {
            let private = harness_env_at(state, -1);
            ffi::lua_pop(state, 1);
            private
        };
        if !harness {
            ffi::luaL_error(state, c"'setfenv' cannot reach the harness's environment".as_ptr());
        }
    }
}

/// The environment of the code that calls the engine function now running ([`push_calling_env`]): none when no Luau function
/// that is not the engine's own is on the stack
pub(crate) fn calling_environment(lua: &Lua) -> Option<LuaTable> {
    // SAFETY: the running thread; the environment found is pushed and taken by exec_raw as its result
    unsafe {
        lua.exec_raw::<Option<LuaTable>>((), |state| {
            ffi::luaL_checkstack(state, 3, c"loadstring".as_ptr());
            if !push_calling_env(state) {
                ffi::lua_pushnil(state);
            }
        })
    }
    .ok()
    .flatten()
}

// The slots of require's frame: its target, then what the continuation goes on with
const TARGET: c_int = 1;
const PHASE: c_int = 2;
// (phases are the VM's integer, which is i32 on wasm32: the browser build matches them against lua_tointegerx)
/// Waiting on a module's load: ask again when resumed
const WAITING: ffi::lua_Integer = 1;

#[inline]
unsafe fn push_cached_require(
    state: *mut ffi::lua_State,
    api: &super::raw::Api,
    engine: &crate::Engine,
    vm: super::vms::Vm,
    module: crate::InstanceId,
) -> bool {
    unsafe {
        let refs = engine.modules.borrow();
        let Some(cached) = refs.cached_result(vm, module) else {
            return false;
        };
        ffi::luaL_checkstack(state, 3, c"require".as_ptr());
        let pushed = match cached {
            None | Some(LuaValue::Nil) => {
                ffi::lua_pushnil(state);
                true
            }
            Some(LuaValue::Boolean(b)) => {
                ffi::lua_pushboolean(state, c_int::from(*b));
                true
            }
            Some(LuaValue::Integer(n)) => {
                ffi::lua_pushinteger(state, *n);
                true
            }
            Some(LuaValue::Number(n)) => {
                ffi::lua_pushnumber(state, *n);
                true
            }
            Some(LuaValue::Vector(v)) => {
                ffi::lua_pushvector(state, v.x(), v.y(), v.z());
                true
            }
            Some(LuaValue::String(s)) => {
                let bytes = s.as_bytes();
                ffi::lua_pushlstring_(state, bytes.as_ptr().cast(), bytes.len());
                true
            }
            Some(other) => api.push_bridged(state, other),
        };
        if pushed {
            drop(refs);
            crate::profiler::caches::hit(crate::profiler::caches::Cache::Requires);
            engine.state.borrow().sched.charge(crate::cost::REQUIRE_KEPT);
            true
        } else {
            false
        }
    }
}

unsafe fn require_body(state: *mut ffi::lua_State) -> c_int {
    unsafe {
        ffi::lua_settop(state, TARGET);
        let kind = ffi::lua_type(state, TARGET);
        // Fast path 1: cached `require(ModuleScript)` returns straight from C (no stack walk in Game/Studio VMs, no RequireBegin call).
        if kind == ffi::LUA_TUSERDATA
            && let Some(api) = require_api(state)
            && let Some(module) = super::raw::stack_instance(state, TARGET)
        {
            let engine = api.engine_ref();
            // (a module of the harness's own tree has a record per realm: lua/modules.rs private_realm, by the slow path)
            if super::modules::harness_owned(engine, module) {
                return require_ask(state);
            }
            let vm = if !engine.split_vms.get() {
                super::vms::Vm::Game
            } else if super::vms::studio_thread_in(engine, state) {
                super::vms::Vm::Studio
            } else if !engine.has_actor_vm.get() {
                super::vms::Vm::Game
            } else {
                caller_vm_from_stack(state, engine.game_env_meta.get())
            };
            if push_cached_require(state, api, engine, vm, module) {
                return 1;
            }
        } else if kind == ffi::LUA_TSTRING
            && let Some(api) = require_api(state)
        {
            // Fast path 2: cached `require("./..." | "../..." | "@self/..." | "@game/...")` resolves directly in C
            // without allocating Strings or round-tripping through mlua `RequireBegin`.
            ffi::luaL_checkstack(state, 5, c"require".as_ptr());
            let mut len = 0usize;
            let ptr = ffi::lua_tolstring(state, TARGET, &mut len) as *const u8;
            let path = if len == 0 { &[] } else { std::slice::from_raw_parts(ptr, len) };
            let engine = api.engine_ref();
            if push_calling_env(state) {
                let caller = if ffi::lua_type(state, -1) == ffi::LUA_TTABLE {
                    ffi::lua_rawgetfield(state, -1, c"script".as_ptr());
                    let id = if ffi::lua_type(state, -1) == ffi::LUA_TUSERDATA {
                        super::raw::stack_instance(state, -1)
                    } else {
                        None
                    };
                    ffi::lua_pop(state, 1);
                    id
                } else {
                    None
                };
                let vm = if !engine.split_vms.get() {
                    super::vms::Vm::Game
                } else if super::vms::studio_thread_in(engine, state) {
                    super::vms::Vm::Studio
                } else if !engine.has_actor_vm.get() {
                    super::vms::Vm::Game
                } else {
                    super::vms::env_realm(state, engine.game_env_meta.get()).0
                };
                ffi::lua_pop(state, 1);
                if let Some(module) = super::modules::resolve_path_cached(engine, path, caller)
                    && push_cached_require(state, api, engine, vm, module)
                {
                    return 1;
                }
            }
        }
        require_ask(state)
    }
}

/// RequireBegin (and RequireRun when the module must load), and what the answer says (prelude.luau Require's loop).
unsafe fn require_ask(state: *mut ffi::lua_State) -> c_int {
    unsafe {
        ffi::lua_settop(state, TARGET);
        ffi::luaL_checkstack(state, 6, c"require".as_ptr());
        let api = require_api(state);
        let need_script = ffi::lua_type(state, TARGET) == ffi::LUA_TSTRING;
        // (a path may name a module of the harness's tree, an instance is one or not)
        let need_private = api.is_some_and(|api| {
            let engine = api.engine_ref();
            if need_script {
                engine.modules.borrow().harness_mounted
            } else {
                super::raw::stack_instance(state, TARGET).is_some_and(|module| super::modules::harness_owned(engine, module))
            }
        });
        ffi::lua_pushvalue(state, extra(1));
        ffi::lua_pushvalue(state, TARGET);
        push_caller(state, api, need_script, need_private);
        // (the VM's key, for RequireRun)
        ffi::lua_pushvalue(state, -1);
        ffi::lua_insert(state, 2);
        ffi::lua_call(state, 3, 3);
        // (vm at 2; status, A, B at 3, 4, 5)
        if ffi::lua_tointegerx(state, 3, std::ptr::null_mut()) == 3 {
            // (run the chunk A for the module B: RequireRun answers as RequireBegin does, 2 when it yielded)
            ffi::lua_pushvalue(state, extra(2));
            ffi::lua_insert(state, 4);
            ffi::lua_pushvalue(state, 2);
            ffi::lua_call(state, 3, 3);
            ffi::lua_remove(state, 3);
        }
        ffi::lua_remove(state, 2);
        match ffi::lua_tointegerx(state, 2, std::ptr::null_mut()) {
            0 => {
                ffi::lua_settop(state, 3);
                1
            }
            1 => {
                // (an error: B is its level, 0 alone, else the requiring line's position)
                let level = ffi::lua_tointegerx(state, 4, std::ptr::null_mut());
                ffi::lua_settop(state, 3);
                raise(state, level != 0)
            }
            _ => {
                ffi::lua_settop(state, TARGET);
                ffi::lua_pushinteger(state, WAITING);
                ffi::lua_yield(state, 0)
            }
        }
    }
}

unsafe fn require_resume(state: *mut ffi::lua_State, _status: c_int) -> c_int {
    unsafe {
        match ffi::lua_tointegerx(state, PHASE, std::ptr::null_mut()) {
            WAITING => require_ask(state),
            _ => ffi::lua_gettop(state),
        }
    }
}

/// Raises the message on top of the stack, after the requiring line's position when `positioned`, charged what a client spends
/// on it (cfunction.rs charge_raised).
unsafe fn raise(state: *mut ffi::lua_State, positioned: bool) -> ! {
    unsafe {
        cfunction::charge_raised(state, positioned);
        if positioned {
            ffi::luaL_where(state, 1);
            ffi::lua_insert(state, -2);
            ffi::lua_concat(state, 2);
        }
        ffi::lua_error(state)
    }
}

/// coroutine.create or wrap (`name`): the VM's own (`native`), after charging the script for the thread it makes as task.spawn
/// does (cost.rs THREAD, through `charge`) and checking its function here, so an error names the line that called it.
pub fn coroutine_function(lua: &Lua, name: &'static str, native: LuaFunction, charge: LuaFunction, seconds: f64, made: Option<LuaFunction>) -> LuaResult<LuaFunction> {
    let made = made.map_or(LuaValue::Nil, LuaValue::Function);
    let extras = vec![LuaValue::Function(native), LuaValue::Function(charge), LuaValue::Number(seconds), made];
    cfunction::raw(lua, name, Kind::Library, coroutine_body, None, extras)
}

unsafe fn coroutine_body(state: *mut ffi::lua_State) -> c_int {
    unsafe {
        ffi::luaL_checkstack(state, 3, c"coroutine".as_ptr());
        ffi::lua_pushvalue(state, extra(2));
        ffi::lua_pushvalue(state, extra(3));
        ffi::lua_call(state, 1, 0);
        // (none at all is `missing argument #1 to 'create' (function expected)`, nil `invalid argument #1 ... got nil`: measured)
        ffi::luaL_checktype(state, 1, ffi::LUA_TFUNCTION);
        ffi::lua_settop(state, 1);
        ffi::lua_pushvalue(state, extra(1));
        ffi::lua_insert(state, 1);
        ffi::lua_call(state, 1, 1);
        // (`made`, given the new thread, which takes its maker's memory category: create's, or the one wrap's function resumes, its
        // C closure's upvalue; lua/globals.rs)
        if ffi::lua_type(state, extra(4)) == ffi::LUA_TFUNCTION && super::globals::memory_categories_set() {
            ffi::lua_pushvalue(state, extra(4));
            if ffi::lua_type(state, -2) == ffi::LUA_TFUNCTION {
                if ffi::lua_getupvalue(state, -2, 1).is_null() {
                    ffi::lua_pushnil(state);
                }
            } else {
                ffi::lua_pushvalue(state, -2);
            }
            if ffi::lua_type(state, -1) == ffi::LUA_TTHREAD {
                ffi::lua_call(state, 1, 0);
            } else {
                ffi::lua_pop(state, 2);
            }
        }
        1
    }
}

//! Remotes in a loopback run: RemoteEvent, UnreliableRemoteEvent and RemoteFunction carry calls between the two sides.
//! Measured in a play session's two sides (Studio 0.747, tools/parity/probes/loopback; docs/engine.md, Log 2026-11-19):
//!
//! - A call converts its arguments first: one that cannot be sent (a table holding itself: `tables cannot be cyclic`) raises
//!   before anything else is looked at, on either side, for a parentless remote too. Then a parentless remote refuses
//!   nothing and sends nothing (an invoke waits for good, even on the wrong side). Each side calls only its own members: on a
//!   client `FireClient can only be called from the server` (before the player argument is looked at), `FireAllClients ...`,
//!   `InvokeClient ...` (after it: `Argument 1 is invalid: expected 'Player' instance type`), on a server `FireServer can only
//!   be called from the client` and `InvokeServer ...`, a server's FireClient then checks its player (`FireClient: player
//!   argument must be a Player object`); an invoke refuses a thread that cannot yield last (`thread is not yieldable`).
//!   Connecting `OnServerEvent` on a client raises `OnServerEvent can only be used on the server` (the member reads), setting
//!   `OnServerInvoke` `OnServerInvoke can only be implemented on the server`, and on a server `OnClientEvent can only be used
//!   on the client`, `OnClientInvoke can only be implemented on the client`. Measured, Studio 0.747, a play session's server
//!   and client and plain ones (tools/parity/probes/remote_call_order.luau, loopback/remote_call_order.luau).
//! - An event reaches the other side's handlers at its receive point (deferred: after the legacy wait() resumptions);
//!   OnServerEvent gets the player first. A remote the receiver lacks (a client-made one, one the server keeps in
//!   ServerStorage) takes nothing and logs nothing. Events reaching a remote nothing listens to wait on it: the first
//!   connection made gets them all, in order, a later one none; 256 wait, and past them each is dropped with the error
//!   `Remote event invocation queue exhausted for <full name>; did you forget to implement OnClientEvent? (N events
//!   dropped)` logged at 1, 2, 4, ... dropped.
//! - UnreliableRemoteEvent: arguments over 1000 encoded bytes (wire.rs `encoded_size`) are dropped with the sender's
//!   warning `Unreliable Event dropped as its payload is too large. Consider reducing the total size of the arguments.
//!   Payload went over by: N bytes`; its events arrive after the frame's reliable messages. ree delivers every one, in
//!   order (no loss is simulated).
//! - RemoteFunction: the caller yields; the callback runs when the call arrives (called, not deferred: before the legacy
//!   wait() resumptions), or once it is set, as a BindableFunction's does (lua/bindable.rs run_own): at the bottom of a thread
//!   of its own, the thread of its last run on that remote when that run returned, with the memory category of the thread that
//!   set it as that thread has it now; its results go back as the arguments do, its error as a string with its script and line
//!   (`error(x, 0)` without, a table as an empty string), and an error it raises before it first yields is logged on its own
//!   side as well, as an uncaught error is (measured, Studio 0.747: loopback/remote_callback_errors.luau,
//!   loopback/remote_callback_threads.luau). A call to a remote the other side lacks waits for good. InvokeClient of a
//!   harness's fake player waits for that player to leave, as in a server run.

use std::{cell::{Cell, RefCell}, rc::Rc};

use mlua::prelude::*;
use rustc_hash::FxHashMap;

use super::{Bridge, Endpoint, Side, bridge::Msg, replicate::To, wire::{self, Wire}};
use crate::lua::bindable;
use crate::{
    Engine, InstanceId, NameId,
    lua::{Args, Flow, Ret, instance_value, none, raise, values},
    scheduler::{DispatchKind, JobTarget},
    signal::{ConnectionId, SignalId},
    value::Value,
};

pub(crate) static LOOPBACK: &str = include_str!("loopback.luau");

/// A caller waiting for an answer: its thread, the remote it called and (a server's InvokeClient) the player called
type HeldCall = (LuaThread, InstanceId, Option<InstanceId>);

/// An invoke waiting for its remote's callback: (call id, arguments, the connection it came on)
type WaitingInvoke = (u32, Box<[Wire]>, Rc<Bridge>);

/// Events waiting on a remote nothing listens to
#[derive(Default)]
struct Queue {
    events: Vec<Vec<Value>>,
    dropped: u64,
}

/// One side's remote state: its callers waiting for an answer, the events waiting for a handler, the invokes waiting for
/// their callback. Its Lua values are its own VM's ([`Remotes::release`] lets them go before the VM).
#[derive(Default)]
pub struct Remotes {
    /// Threads waiting for an answer, the remote they called and (a server's InvokeClient) the player called, by call id (a slot
    /// freed when answered)
    calls: RefCell<Vec<Option<HeldCall>>>,
    free: RefCell<Vec<u32>>,
    /// Events waiting for a first connection, by the remote's event signal
    queued: RefCell<FxHashMap<SignalId, Queue>>,
    /// Invokes waiting for the callback to be set, by remote
    waiting: RefCell<FxHashMap<InstanceId, Vec<WaitingInvoke>>>,
    /// Cached NameId for OnServerEvent / OnClientEvent and OnServerInvoke / OnClientInvoke
    event_id: Cell<Option<NameId>>,
    callback_id: Cell<Option<NameId>>,
}

impl Remotes {
    /// Lets go of every Lua value held (the waiting callers, the queued events), as the side's VM goes or the player leaves
    pub fn release(&self) {
        self.calls.borrow_mut().clear();
        self.free.borrow_mut().clear();
        self.queued.borrow_mut().clear();
        self.waiting.borrow_mut().clear();
    }

    fn hold(&self, thread: LuaThread, remote: InstanceId, player: Option<InstanceId>) -> u32 {
        let mut calls = self.calls.borrow_mut();
        match self.free.borrow_mut().pop() {
            Some(slot) => {
                calls[slot as usize] = Some((thread, remote, player));
                slot
            }
            None => {
                calls.push(Some((thread, remote, player)));
                (calls.len() - 1) as u32
            }
        }
    }

    fn take(&self, call: u32) -> Option<LuaThread> {
        let (thread, _, _) = self.calls.borrow_mut().get_mut(call as usize)?.take()?;
        self.free.borrow_mut().push(call);
        Some(thread)
    }

    /// Callers waiting (tests: none are left when a run ends)
    pub fn waiting_calls(&self) -> usize {
        self.calls.borrow().iter().filter(|call| call.is_some()).count()
    }
}

fn parentless(engine: &Engine, id: InstanceId) -> bool {
    engine.state.borrow().dom.at(id).parent.is_none()
}

fn is_player(engine: &Engine, value: &LuaValue) -> Option<InstanceId> {
    let id = crate::lua::instance_id(value)?;
    engine.reflection.is_a(engine.state.borrow().dom.at(id).class, "Player").then_some(id)
}

/// The receiving side's handlers of `remote` get `arguments`: queued on the remote when nothing listens
fn event_name(side: Side) -> &'static str {
    match side {
        Side::Server => "OnServerEvent",
        Side::Client => "OnClientEvent",
    }
}

/// Registers a linked engine's remote members (after server.luau's, so they win)
pub fn install(lua: &Lua, engine: &Rc<Engine>, side: Side) -> LuaResult<()> {
    let reflection = engine.reflection.clone();
    let name = |text: &str| reflection.name_id(text);
    if let Some(endpoint) = engine.loopback.borrow().as_ref() {
        endpoint.remotes.event_id.set(name(event_name(side)));
        endpoint.remotes.callback_id.set(name(callback_name(side)));
    }
    let classes: Vec<_> = ["RemoteEvent", "UnreliableRemoteEvent"].iter().filter_map(|class| reflection.class_id(class).map(|id| (*class == "UnreliableRemoteEvent", id))).collect();
    let mut behaviors = engine.behaviors.borrow_mut();
    for &(unreliable, class) in &classes {
        if let Some(fire_server) = name("FireServer") {
            behaviors.add_method(class, fire_server, crate::services::method(move |lua, engine, id, args| {
                let captured = captured(lua, engine, args, 1)?;
                if parentless(engine, id) {
                    return Ok(none());
                }
                if side == Side::Server {
                    return raise("FireServer can only be called from the client");
                }
                send_event(engine, id, captured, unreliable, To::All)
            }));
        }
        if let Some(fire_client) = name("FireClient") {
            behaviors.add_method(class, fire_client, crate::services::method(move |lua, engine, id, args| {
                let captured = captured(lua, engine, args, 2)?;
                if parentless(engine, id) {
                    return Ok(none());
                }
                if side == Side::Client {
                    return raise("FireClient can only be called from the server");
                }
                let Some(player) = is_player(engine, args.get(1)) else {
                    return raise("FireClient: player argument must be a Player object");
                };
                if !is_loopback_player(engine, player) {
                    return Ok(none());
                }
                send_event(engine, id, captured, unreliable, To::Player(player))
            }));
        }
        if let Some(fire_all) = name("FireAllClients") {
            behaviors.add_method(class, fire_all, crate::services::method(move |lua, engine, id, args| {
                let captured = captured(lua, engine, args, 1)?;
                if parentless(engine, id) {
                    return Ok(none());
                }
                if side == Side::Client {
                    return raise("FireAllClients can only be called from the server");
                }
                let joined = engine.loopback.borrow().as_ref().is_some_and(|end| end.links.borrow().iter().any(|link| link.joined.get() && !link.left.get()));
                if !joined {
                    return Ok(none());
                }
                send_event(engine, id, captured, unreliable, To::All)
            }));
        }
    }
    drop(behaviors);
    // RemoteFunction: the Luau wrappers raise a callback's error in the caller
    let call = crate::lua::wrapped(lua, engine, "Invoke", {
        let engine = engine.clone();
        move |lua, args| invoke(lua, &engine, side, Args::new(args))
    })?;
    let players = crate::services::get_service(engine, engine.world().game, "Players").map_err(|_| LuaError::runtime("no Players"))?;
    let chunk = crate::lua::modules::load_engine_luau_in(lua, engine, LOOPBACK, "=rur.loopback", None)?;
    // (a thread the chunk parked, resumed as task.spawn resumes one, with no thread price: the call that parked it is priced)
    let resume = {
        let engine = engine.clone();
        lua.create_function(move |lua, thread: LuaThread| {
            crate::scheduler::resume(lua, &engine, &thread, LuaMultiValue::new());
            Ok(())
        })?
    };
    let exports: LuaTable = crate::cost::engine_luau(lua, chunk)?.call((call, instance_value(lua, engine, players)?, resume))?;
    if let Some(function) = reflection.class_id("RemoteFunction") {
        let mut behaviors = engine.behaviors.borrow_mut();
        for member in ["InvokeServer", "InvokeClient"] {
            if let Some(member_name) = name(member) {
                behaviors.add_lua_method(function, member_name, exports.get(member)?);
            }
        }
    }
    engine.clear_member_cache();
    Ok(())
}

/// Whether `player` is a joined client's (one of the server's connections that has not left)
fn is_loopback_player(engine: &Engine, player: InstanceId) -> bool {
    engine
        .loopback
        .borrow()
        .as_ref()
        .is_some_and(|end| end.links.borrow().iter().any(|link| link.player.get().is_some_and(|(server, _)| server == player) && link.joined.get() && !link.left.get()))
}

/// A call's arguments past the first `skip` (`self`, the player) as the network takes them (wire.rs), its tables' copy starting
/// above the call's frame (`self`, the player, the arguments); what cannot be sent raises
#[inline]
fn captured(lua: &Lua, engine: &Engine, args: &Args, skip: usize) -> Result<Box<[Wire]>, Flow> {
    if args.0.len() <= skip {
        return Ok(Box::default());
    }
    wire::capture_iter(lua, engine, args.0.iter().skip(skip), args.0.len()).or_else(bindable::Refused::raise)
}

/// A server's player's event that its client fires too (services.luau R.FireOnClient), into the server's stream when the player is
/// the pair's client's; a client without an engine hears nothing
pub fn fire_on_client(engine: &Engine, player: InstanceId, name: NameId, values: Vec<Value>) {
    if let Some(endpoint) = engine.loopback()
        && is_loopback_player(engine, player)
    {
        send(engine, &endpoint, Msg::Fire { id: player, name, values }, To::Player(player));
    }
}

/// An event a server's method fires on one of its instances that the client's copy fires too, in its place among the frame's
/// changes (a Sound's Played, Paused, Resumed and Stopped: world/sound.rs); `state` is the server's, held by the caller. A client
/// that has no copy of the instance hears nothing (in a session of several clients, those whose view the instance is in).
pub fn fire_on_copies(engine: &Engine, state: &mut crate::State, id: InstanceId, name: NameId, values: Vec<Value>) {
    if engine.loopback.borrow().as_ref().is_some_and(|endpoint| endpoint.side == Side::Server)
        && let Some(log) = state.loopback_log.as_mut()
    {
        log.push(super::replicate::Change::Message(Msg::Fire { id, name, values }, To::View));
    }
}

/// FireServer / FireClient / FireAllClients: the arguments as the call left them ([`captured`]), into the side's stream (a
/// server's to the clients `to` names); an unreliable call over its ceiling is dropped with the sender's warning
fn send_event(engine: &Rc<Engine>, remote: InstanceId, args: Box<[Wire]>, unreliable: bool, to: To) -> Ret {
    if unreliable {
        let Some(endpoint) = engine.loopback() else { return Ok(none()) };
        let size = wire::encoded_size(&args);
        if size > wire::UNRELIABLE_LIMIT {
            engine.warn(format!(
                "Unreliable Event dropped as its payload is too large. Consider reducing the total size of the arguments. Payload went over by: {} bytes",
                size - wire::UNRELIABLE_LIMIT
            ));
            return Ok(none());
        }
        let message = Msg::Event { remote, args };
        super::lazy::pair_sent(engine, &endpoint, &message);
        // (a server of several clients: into each joined client's stream that `to` names)
        let links = endpoint.links.borrow();
        if endpoint.side == Side::Server && links.len() > 1 {
            let last = links.iter().rposition(|link| link.joined.get() && !link.left.get() && to_link(to, link));
            if let Some(last) = last {
                for link in &links[..last] {
                    if link.joined.get() && !link.left.get() && to_link(to, link) {
                        link.send_unreliable(Side::Server, message.clone());
                    }
                }
                links[last].send_unreliable(Side::Server, message);
            }
            return Ok(none());
        }
        endpoint.bridge.send_unreliable(endpoint.side, message);
        return Ok(none());
    }
    let ep_ref = engine.loopback.borrow();
    let Some(ep) = ep_ref.as_ref() else { return Ok(none()) };
    match ep.side {
        Side::Server => {
            drop(ep_ref);
            if let Some(log) = engine.state.borrow_mut().loopback_log.as_mut() {
                log.push(super::replicate::Change::Message(Msg::Event { remote, args }, to));
            }
        }
        Side::Client => {
            let message = Msg::Event { remote, args };
            if !ep.has_lazy.get() {
                ep.bridge.send(Side::Client, message);
            } else {
                let endpoint = ep.clone();
                drop(ep_ref);
                super::lazy::pair_sent(engine, &endpoint, &message);
                endpoint.bridge.send(Side::Client, message);
            }
        }
    }
    Ok(none())
}

/// Whether a server's message to `to` goes to `link`'s client
fn to_link(to: To, link: &Bridge) -> bool {
    match to {
        To::All | To::View => true,
        To::Player(player) => link.player.get().is_some_and(|(held, _)| held == player),
    }
}

/// A reliable message from a side: a server's in its place among its frame's changes (replicate.rs flush), to the clients `to`
/// names, a client's straight into its stream
fn send(engine: &Engine, endpoint: &Rc<Endpoint>, message: Msg, to: To) {
    match endpoint.side {
        Side::Server => {
            if let Some(log) = engine.state.borrow_mut().loopback_log.as_mut() {
                log.push(super::replicate::Change::Message(message, to));
            }
        }
        Side::Client => {
            super::lazy::pair_sent(engine, endpoint, &message);
            endpoint.bridge.send(Side::Client, message)
        }
    }
}

/// loopback.luau's Call(remote, toServer, player, ...): InvokeServer or InvokeClient; the call goes out and the caller yields
/// until its answer; ("fake") for a harness's player. The arguments are converted first (what cannot be sent raises), then
/// InvokeClient checks its player (a nil one: "Argument 1 missing or nil"), a remote in the DataModel the side, and a thread
/// that cannot yield raises `thread is not yieldable` last; a parentless remote's call sends nothing and waits for good
/// (measured in a 0.747 play session's client and server: tools/parity/probes/loopback/remote_call_order.luau,
/// yield_refused.luau)
fn invoke(lua: &Lua, engine: &Rc<Engine>, side: Side, args: Args) -> Ret {
    let Some(endpoint) = engine.loopback() else { return raise("not a loopback run") };
    let Some(remote) = crate::lua::instance_id(args.get(0)) else { return raise("Expected ':' not '.' calling member function InvokeServer") };
    let client_call = matches!(args.get(1), LuaValue::Boolean(true));
    // (the call's frame as Roblox's: `self` and the arguments, the player among them for InvokeClient; wire.rs)
    let skip = 3;
    let captured = if args.0.len() <= skip {
        Box::default()
    } else {
        let height = args.0.len().saturating_sub(skip) + if client_call { 1 } else { 2 };
        wire::capture_iter(lua, engine, args.0.iter().skip(skip), height).or_else(bindable::Refused::raise)?
    };
    let player = if client_call { None } else { is_player(engine, args.get(2)) };
    if !client_call && player.is_none() {
        return raise(if args.get(2).is_nil() { "Argument 1 missing or nil" } else { "Argument 1 is invalid: expected 'Player' instance type" });
    }
    let parented = !parentless(engine, remote);
    if parented && client_call && side == Side::Server {
        return raise("InvokeServer can only be called from the client");
    }
    if parented && !client_call && side == Side::Client {
        return raise("InvokeClient can only be called from the server");
    }
    crate::lua::refuse_unyieldable(&lua.current_thread(), crate::lua::NOT_YIELDABLE)?;
    if !parented {
        return Err(Flow::Yield);
    }
    if let Some(player) = player
        && !is_loopback_player(engine, player)
    {
        return Ok(values([LuaValue::String(lua.create_string("fake")?)]));
    }
    let call = endpoint.remotes.hold(lua.current_thread(), remote, player);
    send(engine, &endpoint, Msg::Invoke { remote, call, args: captured }, player.map_or(To::All, To::Player));
    Err(Flow::Yield)
}

/// The instance ids of the other side's messages, as this side's (a server's: those of the client of `bridge`, the connection
/// they came on)
fn mapper<'a>(engine: &'a Engine, endpoint: &'a Endpoint, bridge: &'a Bridge) -> impl Fn(InstanceId) -> Option<InstanceId> + 'a {
    move |id| match endpoint.side {
        // (a client pairs the server's Studio-only instances as it meets them: lazy.rs)
        Side::Client => super::lazy::to_client(engine, endpoint, id),
        Side::Server => bridge.ids.borrow().map(Side::Server, id),
    }
}

#[inline]
fn cached_event(engine: &Engine, endpoint: &Endpoint) -> Option<NameId> {
    endpoint.remotes.event_id.get().or_else(|| engine.reflection.name_id(event_name(endpoint.side)))
}

#[inline]
fn cached_callback(engine: &Engine, endpoint: &Endpoint) -> Option<NameId> {
    endpoint.remotes.callback_id.get().or_else(|| engine.reflection.name_id(callback_name(endpoint.side)))
}

/// An event at the receive point, come on `bridge`: the receiver's handlers get it (deferred), or the remote keeps it until a
/// first connection; a remote this side lacks takes nothing
pub fn deliver_event(lua: &Lua, engine: &Rc<Engine>, endpoint: &Rc<Endpoint>, bridge: &Rc<Bridge>, remote: InstanceId, args: Box<[Wire]>) -> LuaResult<()> {
    let map = mapper(engine, endpoint, bridge);
    let Some(remote) = map(remote) else { return Ok(()) };
    if engine.state.borrow().dom.get(remote).is_none() {
        return Ok(());
    }
    let mut values = Vec::with_capacity(args.len() + usize::from(endpoint.side == Side::Server));
    if endpoint.side == Side::Server {
        let player = bridge.player.get().map(|(server, _)| server);
        values.push(player.map_or(Value::Nil, Value::Instance));
    }
    for arg in args.into_vec() {
        values.push(wire::delivered(lua, engine, arg, &map)?);
    }
    dispatch_event(engine, endpoint, remote, values)
}

/// [`deliver_event`] from a shared `&[Wire]` (no `Box<[Wire]>` or primitive clones per client of a session)
pub(super) fn deliver_event_ref(lua: &Lua, engine: &Rc<Engine>, endpoint: &Rc<Endpoint>, bridge: &Rc<Bridge>, remote: InstanceId, args: &[Wire]) -> LuaResult<()> {
    let map = mapper(engine, endpoint, bridge);
    let Some(remote) = map(remote) else { return Ok(()) };
    if engine.state.borrow().dom.get(remote).is_none() {
        return Ok(());
    }
    let mut values = Vec::with_capacity(args.len() + usize::from(endpoint.side == Side::Server));
    if endpoint.side == Side::Server {
        let player = bridge.player.get().map(|(server, _)| server);
        values.push(player.map_or(Value::Nil, Value::Instance));
    }
    for arg in args {
        values.push(wire::delivered_ref(lua, engine, arg, &map)?);
    }
    dispatch_event(engine, endpoint, remote, values)
}

fn dispatch_event(engine: &Rc<Engine>, endpoint: &Rc<Endpoint>, remote: InstanceId, values: Vec<Value>) -> LuaResult<()> {
    let Some(event) = cached_event(engine, endpoint) else { return Ok(()) };
    let mut state = engine.state.borrow_mut();
    let signal = crate::instance::event_signal(&mut state, &engine.reflection, remote, event);
    if state.signals.has_handlers(signal) {
        crate::instance::fire_signal_measured(&mut state, signal, values, crate::cost::SignalKind::Remote);
        return Ok(());
    }
    drop(state);
    // nothing listens: the remote keeps it for its first connection (256 at most)
    let mut queued = endpoint.remotes.queued.borrow_mut();
    let queue = queued.entry(signal).or_default();
    if queue.events.len() < 256 {
        queue.events.push(values);
        return Ok(());
    }
    queue.dropped += 1;
    let dropped = queue.dropped;
    drop(queued);
    if dropped.is_power_of_two() {
        let full_name = engine.state.borrow().dom.full_name(&engine.reflection, remote);
        engine.output(
            "error",
            format!("Remote event invocation queue exhausted for {full_name}; did you forget to implement {}? ({dropped} events dropped)", event_name(endpoint.side)),
            None,
        );
    }
    Ok(())
}

/// A connection was made to `signal` (lua/types.rs Connect): when it is a remote's event with events waiting, they go to
/// this connection, in order. On the wrong side Connect is refused first (`OnServerEvent can only be used on the server`).
pub fn connecting(engine: &Engine, signal: SignalId) -> Result<(), Flow> {
    let Some(endpoint) = engine.loopback() else { return Ok(()) };
    let label = engine.state.borrow().signals.get(signal).label.clone();
    let label = label.as_bytes();
    let (server_only, client_only) = (label.ends_with(b".OnServerEvent"), label.ends_with(b".OnClientEvent"));
    if server_only && endpoint.side == Side::Client {
        return raise("OnServerEvent can only be used on the server");
    }
    if client_only && endpoint.side == Side::Server {
        return raise("OnClientEvent can only be used on the client");
    }
    Ok(())
}

/// After a connection to `signal` was made: the events waiting on it go to it
pub fn connected(engine: &Engine, signal: SignalId, connection: ConnectionId) {
    let Some(endpoint) = engine.loopback() else { return };
    let Some(queue) = endpoint.remotes.queued.borrow_mut().remove(&signal) else { return };
    let (_, resume) = crate::cost::signal_costs(crate::cost::SignalKind::Remote);
    let mut state = engine.state.borrow_mut();
    for values in queue.events {
        state.sched.defer_handler(JobTarget::Handler { connection, kind: DispatchKind::Signal(crate::cost::SignalKind::Remote) }, values, resume, signal);
    }
}

/// A callback member is being set (lua/instance.rs): refused on the wrong side
pub fn setting_callback(engine: &Engine, name: NameId) -> Result<(), Flow> {
    let Some(endpoint) = engine.loopback() else { return Ok(()) };
    match (engine.reflection.name(name), endpoint.side) {
        ("OnServerInvoke", Side::Client) => raise("OnServerInvoke can only be implemented on the server"),
        ("OnClientInvoke", Side::Server) => raise("OnClientInvoke can only be implemented on the client"),
        _ => Ok(()),
    }
}

/// A callback member was set: the invokes waiting for it run now
pub fn callback_set(lua: &Lua, engine: &Rc<Engine>, remote: InstanceId) -> LuaResult<()> {
    let Some(endpoint) = engine.loopback() else { return Ok(()) };
    let waiting = endpoint.remotes.waiting.borrow_mut().remove(&remote);
    let Some(waiting) = waiting else { return Ok(()) };
    for (call, args, bridge) in waiting {
        let Some(name) = cached_callback(engine, &endpoint) else { break };
        let callback = match engine.state.borrow().dom.get(remote).and_then(|inst| inst.callback(name)).cloned() {
            Some(LuaValue::Function(cb)) => cb,
            _ => break,
        };
        run_callback(lua, engine, &endpoint, &bridge, remote, name, callback, call, &args)?;
    }
    Ok(())
}

/// An invoke at the receive point, come on `bridge`: its callback runs now on a thread of its own, or once it is set
pub fn deliver_invoke(lua: &Lua, engine: &Rc<Engine>, endpoint: &Rc<Endpoint>, bridge: &Rc<Bridge>, remote: InstanceId, call: u32, args: Box<[Wire]>) -> LuaResult<()> {
    let Some(remote) = mapper(engine, endpoint, bridge)(remote) else { return Ok(()) };
    let Some(name) = cached_callback(engine, endpoint) else { return Ok(()) };
    let callback = {
        let state = engine.state.borrow();
        let Some(inst) = state.dom.get(remote) else { return Ok(()) };
        match inst.callback(name) {
            Some(LuaValue::Function(cb)) => Some(cb.clone()),
            _ => None,
        }
    };
    let Some(callback) = callback else {
        endpoint.remotes.waiting.borrow_mut().entry(remote).or_default().push((call, args, bridge.clone()));
        return Ok(());
    };
    run_callback(lua, engine, endpoint, bridge, remote, name, callback, call, &args)
}

/// [`deliver_invoke`] from a shared `&[Wire]` (clones only if queued awaiting a callback)
pub(super) fn deliver_invoke_ref(lua: &Lua, engine: &Rc<Engine>, endpoint: &Rc<Endpoint>, bridge: &Rc<Bridge>, remote: InstanceId, call: u32, args: &[Wire]) -> LuaResult<()> {
    let Some(remote) = mapper(engine, endpoint, bridge)(remote) else { return Ok(()) };
    let Some(name) = cached_callback(engine, endpoint) else { return Ok(()) };
    let callback = {
        let state = engine.state.borrow();
        let Some(inst) = state.dom.get(remote) else { return Ok(()) };
        match inst.callback(name) {
            Some(LuaValue::Function(cb)) => Some(cb.clone()),
            _ => None,
        }
    };
    let Some(callback) = callback else {
        endpoint.remotes.waiting.borrow_mut().entry(remote).or_default().push((call, args.to_vec().into_boxed_slice(), bridge.clone()));
        return Ok(());
    };
    run_callback(lua, engine, endpoint, bridge, remote, name, callback, call, args)
}

fn callback_name(side: Side) -> &'static str {
    match side {
        Side::Server => "OnServerInvoke",
        Side::Client => "OnClientInvoke",
    }
}

/// The callback of an invoke that arrived, as a client runs it (lua/bindable.rs run_own_remote, as a resumption of its own: the receive
/// point is no script's); its outcome goes back to the caller ([`answered`]) when it ends
#[allow(clippy::too_many_arguments)]
fn run_callback(lua: &Lua, engine: &Rc<Engine>, endpoint: &Rc<Endpoint>, bridge: &Rc<Bridge>, remote: InstanceId, name: NameId, callback: LuaFunction, call: u32, args: &[Wire]) -> LuaResult<()> {
    let map = mapper(engine, endpoint, bridge);
    // (a server's answer goes back to the client that called)
    let caller = bridge.player.get().map(|(server, _)| server);
    let to = if endpoint.side == Side::Server { caller.map_or(To::All, To::Player) } else { To::All };
    let mut arguments = LuaMultiValue::with_capacity(args.len() + usize::from(endpoint.side == Side::Server));
    if endpoint.side == Side::Server {
        arguments.push_back(match caller {
            Some(player) => instance_value(lua, engine, player)?,
            None => LuaValue::Nil,
        });
    }
    for arg in args {
        arguments.push_back(wire::rebuilt(lua, engine, arg, &map)?);
    }
    // (a run that returns after the remote's callback was written over keeps no thread for that function: measured, the callback
    // set back after another one, set from inside its own run, ran on a new thread)
    let current = {
        let engine = engine.clone();
        let callback = callback.clone();
        move || engine.state.borrow().dom.get(remote).and_then(|instance| instance.callback(name)).is_some_and(|value| matches!(value, LuaValue::Function(held) if *held == callback))
    };
    let outcome = bindable::run_own_remote(lua, engine, instance_value(lua, engine, remote)?, callback, arguments, &current, |lua| {
        let engine = engine.clone();
        lua.create_function(move |lua, outcome: LuaTable| {
            let ok: bool = outcome.raw_get(1)?;
            let count: usize = outcome.raw_get::<Option<usize>>("n")?.unwrap_or(1);
            let results: LuaMultiValue = (2..=count).map(|index| outcome.raw_get::<LuaValue>(index)).collect::<LuaResult<_>>()?;
            answered(lua, &engine, call, ok, results, to)
        })
    })?;
    if let Some((ok, results)) = outcome {
        answered(lua, engine, call, ok, results, to)?;
    }
    Ok(())
}

/// A callback's outcome goes back to its caller (results as arguments go, an error as its text; a server's to the client `to`)
fn answered(lua: &Lua, engine: &Rc<Engine>, call: u32, ok: bool, mut results: LuaMultiValue, to: To) -> LuaResult<()> {
    let Some(endpoint) = engine.loopback() else { return Ok(()) };
    let result = if ok {
        // (the results alone are the frame their tables' copy starts above: wire.rs)
        let height = results.len();
        wire::capture_all(lua, engine, results.make_contiguous(), height).map_err(bindable::Refused::text)
    } else {
        match results.into_iter().next().unwrap_or(LuaValue::Nil) {
            LuaValue::String(text) => Err(text.to_string_lossy()),
            LuaValue::Integer(number) => Err(number.to_string()),
            LuaValue::Number(number) => Err(number.to_string()),
            // (a table or other value thrown arrives as an empty text: measured)
            _ => Err(String::new()),
        }
    };
    send(engine, &endpoint, Msg::Return { call, result }, to);
    Ok(())
}

/// An answer at the receive point, come on `bridge`: the caller resumes now with the results, or raises the error
pub fn deliver_return(lua: &Lua, engine: &Rc<Engine>, endpoint: &Rc<Endpoint>, bridge: &Rc<Bridge>, call: u32, result: Result<Box<[Wire]>, String>) -> LuaResult<()> {
    deliver_return_ref(lua, engine, endpoint, bridge, call, result.as_deref().map_err(String::as_str))
}

/// [`deliver_return`] from a shared reference
pub(super) fn deliver_return_ref(lua: &Lua, engine: &Rc<Engine>, endpoint: &Rc<Endpoint>, bridge: &Rc<Bridge>, call: u32, result: Result<&[Wire], &str>) -> LuaResult<()> {
    let Some(thread) = endpoint.remotes.take(call) else { return Ok(()) };
    if !crate::scheduler::can_resume(engine, &thread) {
        return Ok(());
    }
    let map = mapper(engine, endpoint, bridge);
    let mut answer = LuaMultiValue::new();
    match result {
        Ok(results) => {
            answer.push_back(LuaValue::Boolean(true));
            for item in results.iter() {
                answer.push_back(wire::rebuilt(lua, engine, item, &map)?);
            }
        }
        Err(message) => {
            answer.push_back(LuaValue::Boolean(false));
            answer.push_back(LuaValue::String(lua.create_string(message)?));
        }
    }
    crate::scheduler::resume(lua, engine, &thread, answer);
    Ok(())
}

/// A player left: the server's InvokeClient calls waiting on it raise, as a server's do when the player leaves (measured in a
/// 0.747 server, tools/parity/probes/loopback/player_leaving.luau: "Player <name> disconnected during remote call to <the
/// remote's full name>"); the calls waiting on another client stay (clients_leave.luau)
pub fn player_left(lua: &Lua, engine: &Rc<Engine>, endpoint: &Rc<Endpoint>, bridge: &Bridge) -> LuaResult<()> {
    let player = bridge.player.get().map(|(server, _)| server);
    let threads: Vec<(u32, HeldCall)> = {
        let mut calls = endpoint.remotes.calls.borrow_mut();
        calls
            .iter_mut()
            .enumerate()
            .filter_map(|(index, slot)| {
                // (a call on another client stays; one without a player, a lone client's, is the player's)
                if slot.as_ref().is_some_and(|(_, _, on)| on.is_some() && *on != player) {
                    return None;
                }
                slot.take().map(|held| (index as u32, held))
            })
            .collect()
    };
    let name = player.map(|server| engine.state.borrow().dom.at(server).name.to_string()).unwrap_or_default();
    for (call, (thread, remote, _)) in threads {
        endpoint.remotes.free.borrow_mut().push(call);
        if crate::scheduler::can_resume(engine, &thread) {
            let full = {
                let state = engine.state.borrow();
                if state.dom.get(remote).is_some() { state.dom.full_name(&engine.reflection, remote) } else { String::from("RemoteFunction") }
            };
            let message = format!("Player {name} disconnected during remote call to {full}");
            crate::scheduler::resume(lua, engine, &thread, LuaMultiValue::from_iter([LuaValue::Boolean(false), LuaValue::String(lua.create_string(message)?)]));
        }
    }
    Ok(())
}

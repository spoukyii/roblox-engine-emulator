//! What links a loopback pair's two engines: one ordered stream of messages each way, the id maps between the two
//! DataModels, the invokes waiting for an answer, and the counts a run's summary reports. Plain Rust data: no Lua value
//! crosses from one VM to the other (a waiting caller's thread is held only by its own side's table of calls).
//!
//! A message a side sends during its frame goes into that side's open batch; the batch is sealed when the frame ends and
//! delivered at the receiver's next frame start (its receive point, `loopback::receive`), or `latency - 1` frames after
//! that. Measured (tools/parity/probes/loopback/remote_latency.luau): an event echoed by the other side comes back at the
//! start of the sender's next frame, from either side.
//!
//! A session of several clients has a bridge per client. The server's frame is read once ([`Shared`], replicate.rs): one
//! list of messages, each with the clients it goes to; each bridge's stream holds the list, and its client takes its own
//! messages from it at its receive point.

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
};

use crate::{InstanceId, NameId, value::{Str, Value}};


use super::{Side, wire::Wire};

/// One message of a stream.
#[derive(Clone)]
pub enum Msg {
    /// Instances the server made, or that entered the replicated containers, as they are when the batch is sealed: a tree
    /// the client makes and puts under `parent` at once (its first node the root, in GetDescendants' order). `groups`: the
    /// own collision groups of the WorldModels in it that have any, by node index, which their copies take before the tree
    /// enters (services/physics.rs sent_models)
    Tree { parent: InstanceId, nodes: Vec<Node>, groups: Box<[(u32, crate::services::physics::Snapshot)]> },
    /// An instance the client has moved: under `parent` (mapped at delivery), or out of the replicated containers (None)
    Parent { id: InstanceId, parent: Option<InstanceId> },
    /// An instance coming back into the replicated containers: its copy's children that are copies leave it first (each to
    /// nil, in child order), as a client takes them out before the instance enters (replicate.rs `re_enter`)
    Detach { id: InstanceId },
    /// A property's value when its batch was sealed (instance values mapped at delivery); `quiet`: a physics move, which
    /// fires no Changed
    Prop { id: InstanceId, name: NameId, value: Value, quiet: bool },
    /// ApplyMesh replaced the collision geometry without necessarily changing a visible property.
    Mesh { id: InstanceId, binding: crate::meshes_collision::Binding },
    /// An attribute's value when its batch was sealed (nil: removed)
    Attr { id: InstanceId, name: Str, value: Value },
    /// A copy coming back into the containers: the instance's attributes, in place of the copy's, with no event (replicate.rs
    /// whole_state)
    Attributes { id: InstanceId, attributes: Vec<(Str, Value)> },
    /// A tag added or removed
    Tag { id: InstanceId, tag: Str, added: bool },
    /// An instance the server destroyed
    Destroy { id: InstanceId },
    /// RemoteEvent / UnreliableRemoteEvent: OnClientEvent or OnServerEvent with these arguments (instance ids are the
    /// sender's, mapped at delivery)
    Event { remote: InstanceId, args: Box<[Wire]> },
    /// RemoteFunction: the callback with these arguments; `call` names the caller's wait
    Invoke { remote: InstanceId, call: u32, args: Box<[Wire]> },
    /// The answer to an `Invoke`: the callback's results, or its error's text
    Return { call: u32, result: Result<Box<[Wire]>, String> },
    /// An event of the server's player that its client fires too (Player.OnTeleport), its values the same on both sides
    Fire { id: InstanceId, name: NameId, values: Vec<Value> },
    /// PhysicsService collision-group registry snapshot (names + collidable masks; boxed so [`Msg`] stays cache-line sized)
    CollisionGroups(Box<crate::services::physics::Snapshot>),
    /// A WorldModel's own collision groups, as a snapshot: in the place of their first change in a frame, or in front of the
    /// Parent message of a copy that comes back into the replicated containers (a new copy gets them in its Tree)
    WorldGroups { id: InstanceId, snapshot: Box<crate::services::physics::Snapshot> },
    /// An AnimationTrack's change, which the receiver's copy of it follows (animation/mod.rs receive; the Animator's id the
    /// sender's, mapped at delivery): either way, in its place among the frame's messages (replicate.rs track_changed)
    Track(Box<crate::animation::TrackMsg>),
    /// What a client did to its player's own tool `tool` that reaches its server ([`ToolAct`]; services/tools.rs, the client's ids,
    /// mapped at delivery: [`crate::services::tools::from_client`])
    Tool { tool: InstanceId, act: ToolAct },
}

/// A client's act on its player's own tool, for its server ([`Msg::Tool`]; services/tools.rs "A client's own tools")
#[derive(Clone, Copy, Debug)]
pub enum ToolAct {
    /// Its own RightGrip of the tool, equipped in `holder`: the server makes its copy
    Grip { holder: InstanceId, grip: InstanceId },
    /// It moved the tool out of `from` into `to` (its player's Backpack, character or the Workspace): the server moves it when it
    /// has the tool in `from`
    Move { from: InstanceId, to: InstanceId },
    /// Humanoid:EquipTool of a tool it does not hold: the server equips it
    Equip { humanoid: InstanceId },
    /// Tool:Activate (true) or Deactivate: the server's tool fires Activated or Deactivated
    Activate(bool),
}

const _: () = assert!(std::mem::size_of::<Msg>() <= 64);

/// One instance of a [`Msg::Tree`]: the server's id, its class, its parent's index in the tree (none: the root), its
/// replicated properties (instance values the server's ids), attributes, tags and the source a client copy gets
#[derive(Clone)]
pub struct Node {
    pub id: InstanceId,
    pub class: crate::ClassId,
    pub parent: Option<u32>,
    pub props: Vec<(NameId, Value)>,
    pub attributes: Vec<(Str, Value)>,
    pub tags: Vec<Str>,
    pub source: Option<crate::dom::ScriptSource>,
    pub mesh: Option<crate::meshes_collision::Binding>,
    pub json: bool,
    /// Its place in the Studio snapshot and whether its Studio children were made (lazy.rs): the client makes them itself
    pub studio: crate::dom::StudioNode,
    pub studio_flags: u16,
    /// The keys of the bundles that wait to import at it (none: none waits; project::model_assets): the server imports them
    /// when the client looks (lazy.rs)
    pub waits: Vec<String>,
}

/// A server frame's messages in a session of several clients, read once (replicate.rs flush): each with the clients it goes to,
/// a bit for each bridge by its place in the server's list ([`Bridge::bit`])
pub type Shared = Vec<(u64, Msg)>;

/// Messages sealed at the end of a sender's frame, delivered at the receiver's frame `due`: the sender's own, or (a server's
/// frame in a session of several clients) its client's of a [`Shared`] list, by the bridge's bit
pub(super) struct Batch {
    due: u64,
    pub(super) messages: Vec<Msg>,
    pub(super) shared: Option<(std::rc::Rc<Shared>, u64)>,
}

/// What a receiver takes at its receive point ([`Bridge::take_due`]): owned messages, a shared list (borrowed or unwrapped by the
/// last client) without allocating or cloning a copy per client, or several batches when reliable and unreliable / delayed batches
/// arrive on the same frame.
pub(super) enum Due {
    Owned(Vec<Msg>),
    OwnedShared { list: Shared, bit: u64 },
    Shared { shared: std::rc::Rc<Shared>, bit: u64 },
    Batches(Vec<Batch>),
}

impl Batch {
    /// The batch's messages for its receiver: a shared list's are its client's, moved out of the list when this was the last
    /// stream that held it, else copied
    fn take(self) -> Vec<Msg> {
        let Some((shared, bit)) = self.shared else { return self.messages };
        let mut out = self.messages;
        match std::rc::Rc::try_unwrap(shared) {
            Ok(list) => out.extend(list.into_iter().filter(|(mask, _)| mask & bit != 0).map(|(_, message)| message)),
            Err(list) => out.extend(list.iter().filter(|(mask, _)| mask & bit != 0).map(|(_, message)| message.clone())),
        }
        out
    }
}

/// One direction: the sender's open batch and the sealed batches on their way.
#[derive(Default)]
pub struct Stream {
    /// What the sender's frame sent so far, in order (a server's changes are sealed into messages at the frame's end:
    /// replicate.rs)
    pub open: Vec<Msg>,
    /// Unreliable events of the open frame: they arrive after the frame's reliable messages (measured,
    /// tools/parity/probes/loopback/replication_order.luau)
    pub unreliable: Vec<Msg>,
    sealed: VecDeque<Batch>,
}

impl Stream {
    /// Seals the open messages as a batch due at the receiver's frame `due` (nothing when there are none: no allocation)
    fn seal(&mut self, due: u64) {
        if self.open.is_empty() && self.unreliable.is_empty() {
            return;
        }
        let mut messages = std::mem::take(&mut self.open);
        messages.append(&mut self.unreliable);
        self.sealed.push_back(Batch { due, messages, shared: None });
    }

    /// The batches due by the receiver's frame `frame`, oldest first
    fn take_due(&mut self, frame: u64) -> Option<Vec<Msg>> {
        if self.sealed.front().is_none_or(|batch| batch.due > frame) {
            return None;
        }
        let mut out = self.sealed.pop_front().map(Batch::take).unwrap_or_default();
        while self.sealed.front().is_some_and(|batch| batch.due <= frame) {
            if let Some(batch) = self.sealed.pop_front() {
                out.append(&mut batch.take());
            }
        }
        Some(out)
    }

    /// The batches due by the receiver's frame `frame`, oldest first, without cloning shared server lists
    fn take_due_raw(&mut self, frame: u64) -> Option<Due> {
        if self.sealed.front().is_none_or(|batch| batch.due > frame) {
            return None;
        }
        let first = self.sealed.pop_front()?;
        if self.sealed.front().is_none_or(|batch| batch.due > frame) {
            return Some(match first.shared {
                None => Due::Owned(first.messages),
                Some((shared, bit)) if first.messages.is_empty() => match std::rc::Rc::try_unwrap(shared) {
                    Ok(list) => Due::OwnedShared { list, bit },
                    Err(shared) => Due::Shared { shared, bit },
                },
                Some(shared) => Due::Batches(vec![Batch { due: first.due, messages: first.messages, shared: Some(shared) }]),
            });
        }
        let mut batches = Vec::with_capacity(2);
        batches.push(first);
        while self.sealed.front().is_some_and(|batch| batch.due <= frame) {
            if let Some(batch) = self.sealed.pop_front() {
                batches.push(batch);
            }
        }
        Some(Due::Batches(batches))
    }

    pub fn pending(&self) -> usize {
        let shared = |batch: &Batch| batch.shared.as_ref().map_or(0, |(list, bit)| list.iter().filter(|(mask, _)| mask & bit != 0).count());
        self.sealed.iter().map(|batch| batch.messages.len() + shared(batch)).sum::<usize>() + self.open.len() + self.unreliable.len()
    }
}

/// Instance ids of one DataModel by the other's slot: an entry keeps the generation it was made for, so a reused slot
/// finds nothing (a lookup is one array load and a compare).
#[derive(Default)]
pub struct IdMap {
    slots: Vec<(u32, InstanceId)>,
}

const NONE: (u32, InstanceId) = (u32::MAX, InstanceId { index: u32::MAX, generation: u32::MAX });

impl IdMap {
    #[inline]
    pub fn get(&self, from: InstanceId) -> Option<InstanceId> {
        let (generation, to) = *self.slots.get(from.index as usize)?;
        (generation == from.generation).then_some(to)
    }

    pub fn reserve(&mut self, slots: usize) {
        if self.slots.capacity() < slots {
            self.slots.reserve(slots - self.slots.len());
        }
    }

    pub fn set(&mut self, from: InstanceId, to: InstanceId) {
        let index = from.index as usize;
        if self.slots.len() <= index {
            self.slots.resize(index + 1, NONE);
        }
        self.slots[index] = (from.generation, to);
    }

    pub fn remove(&mut self, from: InstanceId) {
        if let Some(slot) = self.slots.get_mut(from.index as usize)
            && slot.0 == from.generation
        {
            *slot = NONE;
        }
    }

    /// Bytes held (the bench's memory row)
    pub fn bytes(&self) -> usize {
        self.slots.capacity() * std::mem::size_of::<(u32, InstanceId)>()
    }
}

/// Server instances and their client copies, both ways.
#[derive(Default)]
pub struct Ids {
    pub to_client: IdMap,
    pub to_server: IdMap,
}

impl Ids {
    pub fn pair(&mut self, server: InstanceId, client: InstanceId) {
        self.to_client.set(server, client);
        self.to_server.set(client, server);
    }

    /// The instance on `to` side of one on the other side
    #[inline]
    pub fn map(&self, to: Side, id: InstanceId) -> Option<InstanceId> {
        match to {
            Side::Client => self.to_client.get(id),
            Side::Server => self.to_server.get(id),
        }
    }
}

/// What a run's summary reports of the link (`summary.loopback`)
#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub messages: [u64; 2],
    pub created: u64,
    pub writes: u64,
}

pub struct Bridge {
    /// Frames each way: a batch sealed at a frame's end is delivered at the receiver's frame start this many frames on (1:
    /// its next frame, the measured minimum of a local session)
    pub latency: u32,
    /// Its place among the server's bridges, as a bit (a session of several clients: [`Shared`] lists name their clients so)
    pub bit: std::cell::Cell<u64>,
    /// The server, as its clients reach it (lazy.rs, bundles): the session's first client holds it ([`super::Link`]), the others
    /// reach it through here
    pub server: RefCell<Option<(mlua::WeakLua, std::rc::Weak<crate::Engine>)>>,
    /// [server to client, client to server]
    streams: [RefCell<Stream>; 2],
    /// Fast idle-frame guards: whether each sender side has open/unreliable messages to seal
    has_open: [Cell<bool>; 2],
    /// Earliest due receiver frame in each sender stream's sealed queue (`u64::MAX` when empty)
    next_due: [Cell<u64>; 2],
    /// Frames each side started (its receive points so far)
    frames: [Cell<u64>; 2],
    pub ids: RefCell<Ids>,
    /// The loopback player: (the server's, the client's)
    pub player: Cell<Option<(InstanceId, InstanceId)>>,
    /// The player has joined (the server's Player is in Players and the client steps)
    pub joined: Cell<bool>,
    /// The server's harness asked to hold the join (Context.HoldJoin) / to join now (Context.Join)
    pub hold_join: Cell<bool>,
    pub join_asked: Cell<bool>,
    /// The player left (Context.Leave): the client steps no more
    pub left: Cell<bool>,
    /// The client is cut off (its server took its player out, or closed a kicked player's connection): nothing more passes
    /// either way, and the client steps on by itself ([`Bridge::cut_off`])
    pub cut: Cell<bool>,
    pub leave_asked: Cell<bool>,
    /// The frame the player joined at (the pair's frames stepped before)
    pub joined_at: Cell<u64>,
    /// A recording samples the server's world
    pub record_server: Cell<bool>,
    pub stats: RefCell<Stats>,
    /// Which properties replicate (made at the join)
    pub filter: RefCell<Option<std::rc::Rc<super::replicate::Filter>>>,
    /// When each server instance came into the replicated containers, until the join's copy (the order it lists them in)
    pub ranks: RefCell<super::replicate::Ranks>,
    /// A session of several clients: the server's instances out of this client's view (another player's PlayerGui), by why
    /// (replicate.rs [`super::replicate::Hidden`]); empty when there is one client
    pub hidden: RefCell<rustc_hash::FxHashMap<InstanceId, super::replicate::Hidden>>,
    /// The client engine (the server's way to it: a bundle the server imports goes to the client's copy at once, lazy.rs)
    pub client: RefCell<std::rc::Weak<crate::Engine>>,
    /// Bundle imports at server instances whose client copies are on their way (in a tree sealed before the import): by the
    /// server's instance, what the import made there as it was then; the copy takes it when its tree arrives (lazy.rs
    /// bundle_imported, replicate.rs apply)
    pub deferred: RefCell<rustc_hash::FxHashMap<InstanceId, Deferred>>,
    /// The client is taking its server's messages (its receive point, loopback/mod.rs receive): a move it makes then is the
    /// server's, never its own (services/tools.rs)
    pub receiving: Cell<bool>,
    /// What the client's services held before the join's copy (its values, its attributes), which a client booting the place's
    /// own scripts shows its ReplicatedFirst scripts until its load (replicate.rs [`super::replicate::stage`])
    pub before_join: RefCell<Vec<super::replicate::Held>>,
}

/// What a bundle import made below a server instance whose client copy is on its way, as it was at the import: the copy takes it
/// when its tree arrives, before the tree enters, and the server's changes after the import follow as messages
pub struct Deferred {
    /// The instance itself (its class and values: a copy that stood for the bundle's root takes them)
    pub root: Node,
    /// The import's instances, in GetDescendants' order: a root's parent is none (the instance)
    pub nodes: Vec<Node>,
    /// The own collision groups of the WorldModels among them, by node index
    pub groups: Vec<(u32, crate::services::physics::Snapshot)>,
    /// The children the import took out (the Studio-only placeholders a bundle replaces)
    pub removed: Vec<InstanceId>,
}

impl Bridge {
    pub fn new(latency: u32) -> Bridge {
        Bridge {
            latency: latency.max(1),
            bit: std::cell::Cell::new(1),
            server: RefCell::new(None),
            streams: Default::default(),
            has_open: [Cell::new(false), Cell::new(false)],
            next_due: [Cell::new(u64::MAX), Cell::new(u64::MAX)],
            frames: Default::default(),
            ids: Default::default(),
            player: Cell::new(None),
            joined: Cell::new(false),
            hold_join: Cell::new(false),
            join_asked: Cell::new(false),
            left: Cell::new(false),
            cut: Cell::new(false),
            leave_asked: Cell::new(false),
            joined_at: Cell::new(0),
            record_server: Cell::new(false),
            stats: Default::default(),
            filter: Default::default(),
            ranks: Default::default(),
            hidden: Default::default(),
            client: RefCell::new(std::rc::Weak::new()),
            deferred: Default::default(),
            receiving: Cell::new(false),
            before_join: Default::default(),
        }
    }

    /// The stream `from` sends on
    #[inline]
    pub fn outgoing(&self, from: Side) -> &RefCell<Stream> {
        &self.streams[from.index()]
    }

    /// Queues a reliable message `from` a side, in order with its others (dropped once the client is cut off)
    #[inline]
    pub fn send(&self, from: Side, message: Msg) {
        if !self.cut.get() {
            let idx = from.index();
            self.streams[idx].borrow_mut().open.push(message);
            self.has_open[idx].set(true);
        }
    }

    /// Queues an unreliable event: after the frame's reliable messages (dropped once the client is cut off)
    #[inline]
    pub fn send_unreliable(&self, from: Side, message: Msg) {
        if !self.cut.get() {
            let idx = from.index();
            self.streams[idx].borrow_mut().unreliable.push(message);
            self.has_open[idx].set(true);
        }
    }

    /// The client is cut off from its server: what either side has not sealed yet is dropped, and nothing either sends from
    /// now on goes out (a real client heard nothing more after its connection closed: its events and calls go nowhere, and its
    /// waiting calls never return). Batches already sealed still arrive.
    pub fn cut_off(&self) {
        self.cut.set(true);
        for (idx, stream) in self.streams.iter().enumerate() {
            let mut stream = stream.borrow_mut();
            stream.open.clear();
            stream.unreliable.clear();
            self.has_open[idx].set(false);
        }
    }

    /// The sender's frame ended: what it sent goes out, due at the other side's frame `latency` frames after its last
    /// started one
    #[inline]
    pub fn seal(&self, from: Side) {
        let idx = from.index();
        if !self.has_open[idx].get() {
            return;
        }
        self.seal_slow(from);
    }

    #[inline(never)]
    fn seal_slow(&self, from: Side) {
        let idx = from.index();
        self.has_open[idx].set(false);
        let receiver = from.other();
        let due = self.frames[receiver.index()].get() + u64::from(self.latency);
        let mut stream = self.streams[idx].borrow_mut();
        let count = stream.open.len() + stream.unreliable.len();
        if count > 0 {
            self.stats.borrow_mut().messages[idx] += count as u64;
            stream.seal(due);
            self.next_due[idx].set(stream.sealed.front().map_or(u64::MAX, |b| b.due));
        }
    }

    /// Appends `extra` reliable messages to `from`'s open batch and seals in one stream borrow.
    pub(super) fn seal_with(&self, from: Side, extra: Vec<Msg>) {
        let idx = from.index();
        if extra.is_empty() && !self.has_open[idx].get() {
            return;
        }
        self.has_open[idx].set(false);
        let due = self.frames[from.other().index()].get() + u64::from(self.latency);
        let mut stream = self.streams[idx].borrow_mut();
        if !extra.is_empty() {
            if stream.open.is_empty() {
                stream.open = extra;
            } else {
                stream.open.extend(extra);
            }
        }
        let count = stream.open.len() + stream.unreliable.len();
        if count > 0 {
            self.stats.borrow_mut().messages[idx] += count as u64;
            stream.seal(due);
            self.next_due[idx].set(stream.sealed.front().map_or(u64::MAX, |b| b.due));
        }
    }

    /// The server's frame ended in a session of several clients: its messages for this bridge's client (those of `shared` its bit
    /// names, and the unreliable events the server sent it) go out, due as [`Bridge::seal`]'s; `count` of them are its client's
    pub fn seal_shared(&self, shared: &std::rc::Rc<Shared>, count: usize) {
        let idx = Side::Server.index();
        if count == 0 && !self.has_open[idx].get() {
            return;
        }
        self.has_open[idx].set(false);
        let due = self.frames[Side::Client.index()].get() + u64::from(self.latency);
        let mut stream = self.streams[idx].borrow_mut();
        // (a session's server sends its reliable messages through the shared list: its own open list stays empty)
        let open = std::mem::take(&mut stream.open);
        let unreliable = std::mem::take(&mut stream.unreliable);
        let total = count + open.len() + unreliable.len();
        if total == 0 {
            return;
        }
        self.stats.borrow_mut().messages[idx] += total as u64;
        if count > 0 || !open.is_empty() {
            let shared = (count > 0).then(|| (shared.clone(), self.bit.get()));
            stream.sealed.push_back(Batch { due, messages: open, shared });
        }
        // (the unreliable events after the frame's reliable ones, as a lone client's: Stream::seal)
        if !unreliable.is_empty() {
            stream.sealed.push_back(Batch { due, messages: unreliable, shared: None });
        }
        self.next_due[idx].set(stream.sealed.front().map_or(u64::MAX, |b| b.due));
    }

    /// `side` starts a frame: the messages due for it now, in order (none: one compare, no allocation)
    pub fn begin_frame(&self, side: Side) -> Option<Vec<Msg>> {
        let frame = self.frames[side.index()].get() + 1;
        self.frames[side.index()].set(frame);
        let from = side.other().index();
        if self.next_due[from].get() > frame {
            return None;
        }
        let mut stream = self.streams[from].borrow_mut();
        let out = stream.take_due(frame);
        self.next_due[from].set(stream.sealed.front().map_or(u64::MAX, |b| b.due));
        out
    }

    /// `side` starts a frame: the messages due for it now without cloning shared server lists (none: one compare, no allocation)
    #[inline]
    pub(super) fn take_due(&self, side: Side) -> Option<Due> {
        let frame = self.frames[side.index()].get() + 1;
        self.frames[side.index()].set(frame);
        let from = side.other().index();
        if self.next_due[from].get() > frame {
            return None;
        }
        self.take_due_slow(from, frame)
    }

    #[inline(never)]
    fn take_due_slow(&self, from: usize, frame: u64) -> Option<Due> {
        let mut stream = self.streams[from].borrow_mut();
        let out = stream.take_due_raw(frame);
        self.next_due[from].set(stream.sealed.front().map_or(u64::MAX, |b| b.due));
        out
    }

    /// Messages on their way, both ways (tests)
    pub fn in_flight(&self) -> usize {
        self.streams.iter().map(|stream| stream.borrow().pending()).sum()
    }
}

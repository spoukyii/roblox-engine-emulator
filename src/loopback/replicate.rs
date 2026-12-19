//! Replication, server to client: the copy of the replicated containers at the join, then the server's changes there, one
//! frame's at a time, in the stream with its remote traffic. Measured in a play session's two sides (Studio 0.747,
//! tools/parity/probes/loopback; docs/engine.md, Log 2026-11-19):
//!
//! - What reaches the client: the children of [`CONTAINERS`] (ReplicatedFirst's only at the join), not ServerStorage's
//!   or ServerScriptService's; the server's own Camera and the harness's RURFixtures stay the server's.
//! - Of an instance: its class, Name, every property but those rbx-dom marks NotReplicated (LocalTransparencyModifier among
//!   them, measured), its attributes and tags; a property holding an instance the client lacks arrives as nil, an attribute
//!   holding one as an InstanceHandle of none (Studio 0.748: [`attribute_ref`]); a server
//!   Script without its source (one whose RunContext is Client with it), a LocalScript or ModuleScript with it.
//! - When: a frame's changes go out when the frame ends, each as its value then, in the order first made: an instance made
//!   and written in the frame arrives whole, three writes to one property give one Changed with the last value, a write
//!   and its revert give none, two properties' Changed come in the order first written, and remote events keep their
//!   place among them (an instance made, parented and passed to FireClient arrives before the event). A write naming an
//!   instance that enters the containers later in the frame goes out right after it, so the client finds what it names (a
//!   Character set to a model before the model's parent: loopback_tests.rs).
//! - Hierarchy: an instance the server unparents or moves out of the containers keeps its copy on the client with Parent
//!   nil (it comes back as the same instance); a destroyed one is destroyed there (one nothing holds is kept until the frame's
//!   flush sends that: [`Change::Moved`]'s `held`). Every move arrives, in order, however
//!   many one frame made (Studio 0.747, tools/parity/probes/loopback/replication_same_frame_moves.luau): out of a parent
//!   and back, through another folder, out of the containers and back are each two moves; a new instance arrives at the
//!   parent it first had in the containers, then moves; a move then a destroy arrive in that order. A move made while the
//!   instance is out of the containers never arrives. An instance coming back into the containers, in the same frame or
//!   later, enters as a client takes a tree it knows: its copy's children leave it, it enters, then each of its children
//!   enters so in turn, a new one arriving in its place (replication_reentry_tree.luau; [`re_enter`]).
//! - Order: each side keeps its lists as a client does (dom.rs Children: out of a list of more than 20 the last child takes a
//!   taken one's place), so the server's changes leave the client's lists in the server's order; but the join's copy lists
//!   each list in the order its children came into the containers ([`Ranks`]: tools/parity/probes/loopback/child_order.luau), a
//!   later client's Players the players before its own the last first ([`push_players`]).
//!
//! The client applies them at its receive point through the engine's setters, so its events fire, deferred, as for a
//! script's change; a physics move arrives without Changed. Of what the client does, only its own tools' moves and grips reach the
//! server (services/tools.rs), and the server sends such a move to its other clients only.

use std::rc::Rc;

use mlua::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{Endpoint, Side, bridge::{Bridge, Msg, Node}};
use crate::{ClassId, Engine, InstanceId, K, NameId, Reflection, State, dom::flags, instance as core, value::{Str, Value}};

/// The services whose children reach the client (measured: a marker Folder in each service the server can parent to,
/// before and after the join, tools/parity/probes/loopback/replicated_services.luau). ReplicatedFirst's only at the join.
pub const CONTAINERS: [&str; 19] = [
    "Workspace",
    "ReplicatedStorage",
    "ReplicatedFirst",
    "Lighting",
    "Players",
    "StarterGui",
    "StarterPack",
    "StarterPlayer",
    "Teams",
    "SoundService",
    "Chat",
    "TextChatService",
    "LocalizationService",
    "MaterialService",
    "TestService",
    "InsertService",
    "MarketplaceService",
    "ProximityPromptService",
    "PolicyService",
];

/// The properties whose values stay on the server, by (class, name; None: any class). Measured (Studio 0.747,
/// tools/parity/probes/loopback/replicated_properties.luau: 70 properties of 25 classes written on the server, before and
/// after the join): every one arrives but LocalTransparencyModifier. rbx-dom's NotReplicated tag is not used: it marks a
/// property not sent as itself (a script's Enabled, sent as Disabled; a part's Color, Size and Position), whose value arrives
/// all the same. A Workspace's CurrentCamera is each side's own; Parent is the hierarchy's. A player's Team each side works
/// out from its TeamColor, Neutral and that side's teams (services/teams.rs; loopback/team_links.luau: the client's events
/// are those of the TeamColor and Neutral it receives). A joint's Transform (a Motor6D's, an AnimationConstraint's, a Bone's: the
/// classes that have one) stays on the side that wrote it, either way, and so does where it puts the parts: each side's Animator
/// poses its own rigs from the tracks that replicate (measured, Studio 0.747 sessions of a server and two clients, two takes: a
/// Transform written on either side reads the identity on the others, the part it moves at rest there;
/// tools/parity/probes/loopback/animation_replication.luau; animation/mod.rs receive).
const NOT_REPLICATED: [(Option<&str>, &str); 4] = [(None, "LocalTransparencyModifier"), (None, "Transform"), (Some("Workspace"), "CurrentCamera"), (Some("Player"), "Team")];

/// When each server instance came into the replicated containers, from the link to the join's copy: the order a joining client
/// is sent each list in (Studio 0.747, client and server: tools/parity/probes/loopback/child_order.luau). The server keeps its
/// lists as a client does (dom.rs Children), but the copy lists a list's children in the order they came into the containers:
/// one taken out closes its gap there, one that leaves the containers and comes back goes last, one moved to another list in
/// them and back keeps its place, and a tree that comes in is ranked in its walk's order then (a list it brings keeps the order
/// it had). The instances there at the link are ranked in the server's order then; each that comes in later is ranked after
/// every other ([`install_ranks`]); the copy lists each list by rank, a child with none (made there without a Parent change:
/// a lazily made one) right after the child before it ([`push_joined`]).
#[derive(Default)]
pub struct Ranks {
    /// By dom slot, the instance's rank (0: none)
    by_slot: Vec<u64>,
    next: u64,
    /// Ranking (from the link to the join's copy)
    on: bool,
}

impl Ranks {
    #[inline]
    fn of(&self, id: InstanceId) -> u64 {
        self.by_slot.get(id.index as usize).copied().unwrap_or(0)
    }

    /// Ranks `root` and what is below it after every instance ranked so far, in GetDescendants' order
    fn rank_tree(&mut self, state: &State, root: InstanceId) {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            self.next += 1;
            let slot = node.index as usize;
            if self.by_slot.len() <= slot {
                self.by_slot.resize(slot + 1, 0);
            }
            self.by_slot[slot] = self.next;
            stack.extend(state.dom.at(node).children.iter().rev());
        }
    }
}

/// Whether `at` is one of the replicated containers or inside one (`classes`: theirs)
fn in_containers(state: &State, game: InstanceId, classes: &[ClassId], mut at: Option<InstanceId>) -> bool {
    while let Some(node) = at {
        let Some(instance) = state.dom.get(node) else { return false };
        if instance.parent == Some(game) {
            return classes.contains(&instance.class);
        }
        at = instance.parent;
    }
    false
}

/// Starts the server's [`Ranks`] (a loopback pair's link): what the containers hold now is ranked in the server's order, and a
/// hook ranks each instance that comes into them until the join's copy.
pub fn install_ranks(server: &Rc<Engine>, bridge: &Rc<Bridge>) {
    let game = server.world().game;
    let classes: Vec<ClassId> = CONTAINERS.iter().filter_map(|&name| server.reflection.class_id(name)).collect();
    let excluded = excluded(server);
    {
        let state = server.state.borrow();
        let mut ranks = bridge.ranks.borrow_mut();
        ranks.on = true;
        for (_, service) in containers(server) {
            for &child in state.dom.at(service).children.iter().filter(|child| !excluded.contains(child)) {
                ranks.rank_tree(&state, child);
            }
        }
    }
    let mut hooks = server.hooks.borrow_mut();
    let ranks = bridge.clone();
    hooks.hierarchy_changed.push(Box::new(move |state, id, old, new| {
        let mut ranks = ranks.ranks.borrow_mut();
        if ranks.on && new.is_some() && in_containers(state, game, &classes, new) && !in_containers(state, game, &classes, old) {
            ranks.rank_tree(state, id);
        }
    }));
    let ranks = bridge.clone();
    hooks.instance_freed.push(Box::new(move |_, id| {
        if let Some(rank) = ranks.ranks.borrow_mut().by_slot.get_mut(id.index as usize) {
            *rank = 0;
        }
    }));
}

/// Pushes `node`'s children onto the join's copy `stack` (each with `copy`, its client copy), so they pop in the order the copy
/// lists them in: by rank ([`Ranks`]), a child with none right after the child before it in the server's list. `keyed` is
/// scratch.
fn push_joined(state: &State, ranks: &Ranks, node: InstanceId, copy: InstanceId, keyed: &mut Vec<(u64, InstanceId)>, stack: &mut Vec<(InstanceId, InstanceId)>) {
    rank_children(state, ranks, node, keyed);
    stack.extend(keyed.iter().rev().map(|&(_, child)| (child, copy)));
}

/// The Players of the join's copy into the client whose player is `own` ([`push_joined`]'s order but one): the players that came in
/// before its own are listed with the last of them first, then the others in the order they came (measured, Studio 0.747, sessions
/// of four real clients joined one after another, two takes alike: clients 2 to 4 listed 2,1 / 3,2,1 / 4,3,1,2, their own first and
/// a later player after them; tools/parity/probes/loopback/clients_order.luau, clients_join_lists.luau. Measured up to three players
/// before a client; the other lists a later client is sent come in an order of the session's join stream that follows no rule of
/// the list, which a roster joining at one boundary does not have: clients_join_lists.luau, known-loopback.json)
fn push_players(state: &State, ranks: &Ranks, players: InstanceId, copy: InstanceId, own: InstanceId, keyed: &mut Vec<(u64, InstanceId)>, stack: &mut Vec<(InstanceId, InstanceId)>) {
    rank_children(state, ranks, players, keyed);
    if let Some(at) = keyed.iter().position(|&(_, child)| child == own).filter(|&at| at > 1) {
        keyed[..at].rotate_right(1);
    }
    stack.extend(keyed.iter().rev().map(|&(_, child)| (child, copy)));
}

/// `node`'s children in `keyed` (cleared first) as the join's copy lists them ([`push_joined`])
fn rank_children(state: &State, ranks: &Ranks, node: InstanceId, keyed: &mut Vec<(u64, InstanceId)>) {
    keyed.clear();
    let (mut key, mut sorted) = (0, true);
    for &child in &state.dom.at(node).children {
        let rank = ranks.of(child);
        if rank != 0 {
            sorted &= rank > key;
            key = rank;
        }
        keyed.push((key, child));
    }
    if !sorted {
        crate::sort::by_key(keyed, |&(key, _)| key);
    }
}

/// What the server did this frame that the client may have to hear of, in the order first done (sealed at the frame's
/// end by [`flush`]: values are read then).
pub enum Change {
    /// An instance's parent changed: to `parent`, in the replicated containers after it (`inside`) and before it (`was`); `held`:
    /// a copy the client has, out of the tree, pinned until this is sealed; `by`: the player whose client made the move (its own
    /// tool's: services/tools.rs), which is not sent it
    Moved { id: InstanceId, parent: Option<InstanceId>, inside: bool, was: bool, held: bool, by: Option<InstanceId> },
    Prop(InstanceId, NameId, bool),
    Attr(InstanceId, Str),
    Tag(InstanceId, Str),
    /// A remote message, in its place among the changes, and whom it goes to (a session of several clients: [`To`])
    Message(Msg, To),
    /// The collision-group registry changed (services/physics.rs): logged at the first change since the last flush, which
    /// sends the registry as it then is in this place, once however often it changed
    CollisionGroups,
    /// A WorldModel's own collision groups changed (services/physics.rs): logged at their first change since the last flush,
    /// which sends them as they then are in this place, once however often they changed
    WorldGroups(InstanceId),
    Mesh(InstanceId),
}

/// Whom a server's remote message goes to: every client, one player's (FireClient, InvokeClient, a call's answer), or the
/// clients whose view its instance is in (an event a client's copy fires too: a Sound's)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum To {
    All,
    Player(InstanceId),
    View,
}

/// Which properties replicate ([`NOT_REPLICATED`])
#[derive(Default)]
pub struct Filter {
    names: [NameId; 2],
    names_len: u8,
    pairs: [(ClassId, NameId); 2],
    pairs_len: u8,
    /// Animator, whose copy arriving brings its playing tracks ([`enter_new`])
    animator: Option<ClassId>,
    /// Player and PlayerGui, cached once for [`Views`] and [`flush_log`]
    player: Option<ClassId>,
    gui: Option<ClassId>,
    /// Sound, cached once so [`node_of`] skips [`crate::world::sound::put_read`] on non-Sound nodes
    sound: Option<ClassId>,
    /// The server's Players, set at the join: a lone client's frame is routed by view while it holds another player ([`flush`])
    players: Option<InstanceId>,
}

impl Filter {
    pub fn new(reflection: &Reflection) -> Filter {
        let mut filter = Filter {
            animator: reflection.class_id("Animator"),
            player: reflection.class_id("Player"),
            gui: reflection.class_id("PlayerGui"),
            sound: reflection.class_id("Sound"),
            ..Filter::default()
        };
        for (class, name) in NOT_REPLICATED {
            let Some(name) = reflection.name_id(name) else { continue };
            match class {
                None => {
                    let at = filter.names_len as usize;
                    debug_assert!(at < filter.names.len());
                    if at < filter.names.len() {
                        filter.names[at] = name;
                        filter.names_len += 1;
                    }
                }
                Some(class) => {
                    if let Some(class) = reflection.class_id(class) {
                        let at = filter.pairs_len as usize;
                        debug_assert!(at < filter.pairs.len());
                        if at < filter.pairs.len() {
                            filter.pairs[at] = (class, name);
                            filter.pairs_len += 1;
                        }
                    }
                }
            }
        }
        filter
    }

    /// Whether property `name` of an instance of `class` replicates
    #[inline]
    pub fn replicates(&self, reflection: &Reflection, class: ClassId, name: NameId) -> bool {
        if name == K::Parent as NameId || self.names[..self.names_len as usize].contains(&name) {
            return false;
        }
        let pairs = &self.pairs[..self.pairs_len as usize];
        !pairs.iter().any(|&(owner, denied)| denied == name && reflection.class(class).is_a(owner))
    }
}

/// Whether a server's changes of `id` reach clients, for what they cost it (cost.rs replicated_write): Some(whether a client is
/// connected) when `id` is in one of [`CONTAINERS`] (flags::REPLICATED once a client joined; before, found by its ancestors, as a
/// server prices it with no client too), else None. A client's or edit run's writes never do. Its ancestors walked only before a
/// client joins: a server with no client spends 0.1 us more on such a write all the same.
pub fn replication(engine: &Engine, state: &State, id: InstanceId) -> Option<bool> {
    if !engine.options.server() {
        return None;
    }
    let clients = state.loopback_log.is_some();
    let inside = if clients {
        state.dom.at(id).flags & flags::REPLICATED != 0
    } else {
        let game = engine.world().game;
        let mut node = id;
        loop {
            match state.dom.at(node).parent {
                None => break false,
                Some(parent) if parent == game => break CONTAINERS.contains(&&*engine.reflection.class(state.dom.at(node).class).name),
                Some(parent) => node = parent,
            }
        }
    };
    inside.then_some(clients)
}

/// Whether property `name` of an instance of `class` replicates ([`NOT_REPLICATED`]), without a [`Filter`]
pub fn property_replicates(reflection: &Reflection, class: ClassId, name: NameId) -> bool {
    if name == K::Parent as NameId {
        return false;
    }
    let property = reflection.name(name);
    !NOT_REPLICATED.iter().any(|&(owner, denied)| denied == property && owner.is_none_or(|owner| reflection.is_a(class, owner)))
}

/// The services of `engine` that replicate, by name, as they are now (found, not made)
fn containers(engine: &Engine) -> Vec<(&'static str, InstanceId)> {
    let game = engine.world().game;
    CONTAINERS.iter().filter_map(|&name| crate::services::find_service(engine, game, name).map(|id| (name, id))).collect()
}

/// Makes what waits below `root` that only the server can make and the join is to copy: a lazily imported plan's levels
/// not made yet (a level made later is made without the engine's hooks, so nothing would send it). A manifest bundle that
/// waits to import stays waiting (project.rs `bundle_waits`: the join copies its placeholder, and the server imports it when
/// either side looks: lazy.rs), but in a world (the Workspace, a WorldModel), whose walks and recorder read it whole with
/// no script looking, it is imported now with all below it, as before; the Studio snapshot's placeholders stay lazy (each
/// side makes its own) outside those.
fn make_lazy_regions(server: &Engine, root: InstanceId, excluded: &[InstanceId]) {
    let mut in_worlds = Vec::new();
    {
        let mut state = server.state.borrow_mut();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if excluded.contains(&node) {
                continue;
            }
            if crate::project::bundle_waits(&state, node) && state.dom.home(node).is_some() {
                in_worlds.push(node);
                continue;
            }
            if state.dom.at(node).has(flags::LAZY_PENDING) {
                crate::project::materialize_lazy(&mut state, &server.reflection, node);
            }
            state.dom.at(node).children.copy_to(&mut stack);
        }
    }
    for node in in_worlds {
        if server.state.borrow().dom.get(node).is_some() {
            crate::project::materialize_deep(server, node);
        }
    }
}

/// The copy flags an instance's copy takes of it: whether it is a Studio-only placeholder, whether its Studio children were
/// made (lazy.rs), whether it is a bundle's placeholder (project::model_assets: the client's copy waits for the server to
/// import it), and whether bundles wait below it (a move of the copy into the client's world imports them first)
const COPIED_FLAGS: u16 = flags::STUDIO_ONLY | flags::MATERIALIZED | flags::BUNDLE_ROOT | flags::LAZY_ABOVE;

/// What a copy keeps of its original's place in the Studio snapshot and its lazy state: the node (none for a script's
/// instance) and [`COPIED_FLAGS`]
#[inline]
fn studio_of(instance: &crate::dom::Instance) -> (crate::dom::StudioNode, u16) {
    let node = if instance.flags & flags::SCRIPT_CREATED != 0 { crate::dom::StudioNode::None } else { instance.studio_node() };
    (node, instance.flags & COPIED_FLAGS)
}

/// Notes on the client which of the copies `ids` maps the server's instances `originals` to wait for bundles the server
/// imports when the client looks (project::model_assets `waits_remotely`)
#[cfg(feature = "bundles")]
fn mirror_waiting(server: &State, client: &mut State, ids: &super::bridge::Ids, originals: impl Iterator<Item = InstanceId>) {
    for original in originals {
        if let Some(copy) = ids.to_client.get(original)
            && client.dom.get(copy).is_some()
        {
            let keys = server.project.model_assets.waiting_keys(original).cloned();
            client.project.model_assets.set_remote(copy, keys);
        }
    }
}

/// The server instances that never replicate: its Camera, the harness's RURFixtures
fn excluded(server: &Engine) -> Vec<InstanceId> {
    let world = server.world();
    let mut out = vec![world.camera];
    let state = server.state.borrow();
    if let Some(storage) = crate::services::find_service(server, world.game, "ReplicatedStorage")
        && let Some(fixtures) = state.dom.find_child(storage, b"RURFixtures")
    {
        out.push(fixtures);
    }
    out
}

/// A client joining ([`join`]): its engine, its bridge, its player on the server and its own local player
pub struct Joining<'a> {
    pub client: &'a Rc<Engine>,
    pub bridge: &'a Rc<Bridge>,
    pub server_player: InstanceId,
    pub client_player: InstanceId,
}

/// The join's copy of the server's replicated containers into each joining client (a session of several clients joins them
/// all at once, in roster order), and the hooks that log the server's changes from then on. The server's lazily made regions
/// are made first (the copy is of instances). Each client's player pairs with its local player, and the containers a server
/// makes for it (Backpack, PlayerGui, StarterGear) with the client's of their class, made where the client has none. Another
/// player's PlayerGui is not copied: a client never has one (measured, a 0.747 session of two clients,
/// tools/parity/probes/loopback/clients_private.luau: each client saw the other's Player with its Backpack and StarterGear and
/// what was in them, and no PlayerGui), a lone client's of the players a harness let in with no client of their own neither.
/// No event fires for the copy: no client script runs yet.
pub fn join(server: &Rc<Engine>, joining: &[Joining]) -> Result<(), String> {
    let mut filter = Filter::new(&server.reflection);
    filter.players = crate::services::find_service(server, server.world().game, "Players");
    let filter = Rc::new(filter);
    let excluded = excluded(server);
    for joiner in joining {
        // (what both sides hold from the start and the server sends, as it has it now: services/starting.rs)
        crate::services::starting::share(server, joiner.client);
    }
    let services = containers(server);
    for &(_, service) in &services {
        // (what only the server can make, made now: a lazily imported plan's instances; a bundle that waits to import stays
        // waiting, and the Studio snapshot's placeholders stay lazy: lazy.rs)
        crate::timing::time("loopback: join: make the server's lazy regions", || make_lazy_regions(server, service, &excluded));
    }
    // each client's services, made where it has none (with no state borrowed: services run code as they are made)
    let mut pairs_of = Vec::with_capacity(joining.len());
    for joiner in joining {
        let game = joiner.client.world().game;
        let mut pairs = Vec::with_capacity(services.len());
        for &(name, service) in &services {
            let copy = crate::services::get_service(joiner.client, game, name).map_err(|_| format!("the client cannot make {name}"))?;
            pairs.push((name, service, copy));
        }
        pairs_of.push(pairs);
    }
    // (what each client's services hold before the copy: a client booting the place's own scripts shows its ReplicatedFirst
    // scripts that until its load, [`stage`])
    for (joiner, pairs) in joining.iter().zip(&pairs_of) {
        let state = joiner.client.state.borrow();
        let held = pairs.iter().filter(|&&(name, _, _)| name != "ReplicatedFirst").map(|&(_, _, copy)| Held::of(&state, copy)).collect();
        *joiner.bridge.before_join.borrow_mut() = held;
    }
    let copying = crate::timing::start("loopback: join: copy");
    // (each list in the order its children came into the containers: Ranks, which stop here)
    let ranks = std::mem::take(&mut *joining[0].bridge.ranks.borrow_mut());
    // (the players' PlayerGuis: each client is sent its own alone)
    let guis = player_guis(server);
    let server_end = server.loopback();
    for (joiner, pairs) in joining.iter().zip(&pairs_of) {
        let private: Vec<InstanceId> = guis.iter().filter(|&&(player, _)| player != joiner.server_player).map(|&(_, gui)| gui).collect();
        copy_into(server, server_end.as_deref(), joiner, pairs, &ranks, &filter, &excluded, &private);
    }
    copying.stop();
    // the server's replicated instances from now on, and the hooks that log their changes (ReplicatedFirst replicates no
    // more after the join)
    {
        let mut state = server.state.borrow_mut();
        for &(name, service) in &services {
            if name == "ReplicatedFirst" {
                continue;
            }
            mark(&mut state, service, true, &excluded);
        }
    }
    for joiner in joining {
        let (client, bridge) = (joiner.client, joiner.bridge);
        // Copy the server's collision-group registry before client scripts run (tools/parity/probes/loopback/collision_groups.luau)
        if let Some(snapshot) = crate::services::physics::snapshot(server) {
            crate::services::physics::apply_snapshot(client, snapshot);
        }
        // and the own groups of the WorldModels the join copied
        for (id, snapshot) in crate::services::physics::model_snapshots(server) {
            let copy = bridge.ids.borrow().to_client.get(id);
            if let Some(copy) = copy {
                crate::services::physics::apply_model_snapshot(client, copy, snapshot);
            }
        }
        // (the manifest's aliases, for the client's own requests at its copy of the mount: project::model_assets share_aliases)
        #[cfg(feature = "bundles")]
        crate::project::model_assets::share_aliases(server, client, &|id| bridge.ids.borrow().to_client.get(id));
    }
    server.state.borrow_mut().loopback_log = Some(Vec::new());
    let bridges: Vec<Rc<Bridge>> = joining.iter().map(|joiner| joiner.bridge.clone()).collect();
    install(server, &bridges, filter, excluded);
    for joiner in joining {
        install_client(joiner.client, joiner.bridge);
    }
    // the tracks the server's Animators play: each client's copy of an Animator plays them on from where they are (measured: a track
    // the server played before a client joined plays on that client at the server's time; animation/mod.rs carried)
    let tracks = {
        let state = server.state.borrow();
        crate::animation::carried(server, &state, |animator| state.dom.get(animator).is_some_and(|instance| instance.flags & flags::REPLICATED != 0))
    };
    for joiner in joining {
        for track in tracks.iter().filter(|track| track.except != Some(joiner.server_player)) {
            let copy = joiner.bridge.ids.borrow().to_client.get(track.animator);
            if let Some(copy) = copy {
                crate::animation::receive(joiner.client, copy, &track.asset, &track.op, None);
            }
        }
    }
    Ok(())
}

/// A client service's values and attributes as it held them before the join's copy ([`stage`])
pub struct Held {
    service: InstanceId,
    props: Vec<(NameId, Value)>,
    attributes: Vec<(Str, Value)>,
}

impl Held {
    fn of(state: &State, service: InstanceId) -> Held {
        let instance = state.dom.at(service);
        let props = instance.props.iter().map(|(name, value)| (name, value.clone())).collect();
        Held { service, props, attributes: attributes_of(instance) }
    }
}

/// An instance's attributes, in their order
fn attributes_of(instance: &crate::dom::Instance) -> Vec<(Str, Value)> {
    if instance.has_cold() { instance.cold().attributes.iter().cloned().collect() } else { Vec::new() }
}

/// The services whose part of the load a 0.747 client takes first, in this order (measured: [`stage`]); the other containers'
/// follow, in [`CONTAINERS`]' order
const ARRIVAL: [&str; 9] = ["Lighting", "SoundService", "StarterPack", "StarterGui", "StarterPlayer", "Workspace", "Players", "Teams", "ReplicatedStorage"];

/// What a client booting the place's own scripts takes in at its load, after its ReplicatedFirst scripts started ([`stage`])
pub struct Load {
    /// By service, in the order they arrive
    services: Vec<Arrival>,
    /// The local player's children that arrive after the DataModel's Loaded: StarterGear, then Backpack and any other
    after: Vec<InstanceId>,
    player: Option<InstanceId>,
}

/// A service's part of a [`Load`]: the values its server gives it that differ from what it held before the join, the server's
/// attributes when they differ, and the children that come into it, in their order
struct Arrival {
    service: InstanceId,
    values: Vec<(NameId, Value)>,
    attributes: Option<Vec<(Str, Value)>>,
    children: Vec<InstanceId>,
}

/// A joined loopback client booting the place's own scripts (loopback/mod.rs boot), before its ReplicatedFirst scripts start: the
/// join's copy is taken back to what a 0.747 client holds when they start, and the rest kept for its [`Load`] (None for a client
/// with nothing held: not a joined loopback client, or one staged already).
///
/// Measured, roblox-sim 0.747 (one server, a client in a process of its own, offline; a place `rojo build` made with values,
/// attributes and children in nine services, 40 and 20,000 parts, StreamingEnabled, Deferred and Immediate; two takes each, kit
/// parity-backlog/probe/boot-rf-tree): at the first ReplicatedFirst script's first line the Workspace holds its Camera only, and
/// the other containers nothing but ReplicatedFirst's own and Players' local player, which holds PlayerGui and PlayerScripts, both
/// empty. The services read the values a client starts with (Gravity 196.2, ClockTime 14, StarterPlayer.CameraMaxZoomDistance
/// 400) and have no attributes, while the local player's own values are the server's (CameraMaxZoomDistance 50, TeamColor,
/// Neutral); its Team is nil (Teams is empty) and GetTagged finds nothing. The rest comes at the load ([`load`]). The services'
/// part arrives in [`ARRIVAL`]'s order, each service's values before its children: Lighting, SoundService, StarterPack, StarterGui,
/// StarterPlayer, Workspace, Players, Teams, then ReplicatedStorage's (a session sent one Script of it first and its BaseParts,
/// the Workspace's included, after everything else: not followed, a service's children arrive in their order, each whole).
///
/// The copy's children are taken out of the tree with no events (nothing of the client ran yet: the join made them with none),
/// kept (pinned) until they enter, and its services' values and attributes put back as they were.
pub fn stage(engine: &Rc<Engine>) -> Option<Load> {
    let endpoint = engine.loopback()?;
    let bridge = &endpoint.bridge;
    if endpoint.side != Side::Client || !bridge.joined.get() {
        return None;
    }
    let held = std::mem::take(&mut *bridge.before_join.borrow_mut());
    if held.is_empty() {
        return None;
    }
    let filter = bridge.filter.borrow().clone()?;
    let reflection = &engine.reflection;
    let world = engine.world();
    let player = world.local_player;
    // (what a look makes is made now, so it is taken out with the rest and a look before the load makes nothing new: the
    // services' Studio-only children of a place's snapshot, its player's starting children with PlayerScripts, no second Backpack)
    for held in &held {
        crate::lua::instance::materialize(engine, held.service);
    }
    if let Some(player) = player {
        crate::services::starting::make(engine, player);
    }
    let kept = [reflection.class_id("PlayerGui"), reflection.class_id("PlayerScripts")];
    // (the Workspace's SignalBehavior is the server's from the start: the scripts' events run as it says, and no Changed comes)
    let signal_behavior = reflection.name_id("SignalBehavior");
    let rank = |name: &str| ARRIVAL.iter().position(|&n| n == name).unwrap_or_else(|| ARRIVAL.len() + CONTAINERS.iter().position(|&n| n == name).unwrap_or(CONTAINERS.len()));
    let mut services: Vec<(usize, Arrival)> = Vec::with_capacity(held.len());
    let mut after = Vec::new();
    {
        let mut state = engine.state.borrow_mut();
        for Held { service, props, attributes } in held {
            let Some(instance) = state.dom.get(service) else { continue };
            let class = instance.class;
            let mut props = props;
            if let Some(name) = signal_behavior
                && let Some(value) = instance.props.get(name)
            {
                match props.binary_search_by_key(&name, |&(n, _)| n) {
                    Ok(at) => props[at].1 = value.clone(),
                    Err(at) => props.insert(at, (name, value.clone())),
                }
            }
            let before = |name: NameId| props.binary_search_by_key(&name, |&(n, _)| n).ok().map(|at| &props[at].1);
            let values: Vec<(NameId, Value)> = instance
                .props
                .iter()
                .filter(|&(name, value)| filter.replicates(reflection, class, name) && !before(name).is_some_and(|held| held.same(value)))
                .map(|(name, value)| (name, value.clone()))
                .collect();
            let now = attributes_of(instance);
            let differ = now.len() != attributes.len() || now.iter().zip(&attributes).any(|(a, b)| a.0 != b.0 || !a.1.same(&b.1));
            let children: Vec<InstanceId> = instance.children.iter().copied().filter(|&child| Some(child) != player && child != world.camera).collect();
            let order = rank(&reflection.class(class).name);
            let target = state.dom.at_mut(service);
            target.props = crate::dom::Props::from(props);
            if differ {
                target.set_attributes(attributes.into());
            }
            for &child in &children {
                state.dom.detach(child);
                state.dom.pin(child);
            }
            services.push((order, Arrival { service, values, attributes: differ.then_some(now), children }));
        }
        if let Some(player) = player {
            let mut others: Vec<InstanceId> = state.dom.at(player).children.iter().copied().filter(|&child| !kept.contains(&Some(state.dom.at(child).class))).collect();
            // (StarterGear first, then Backpack: measured)
            if let Some(gear) = reflection.class_id("StarterGear")
                && let Some(at) = others.iter().position(|&child| state.dom.at(child).class == gear)
            {
                let gear = others.remove(at);
                others.insert(0, gear);
            }
            for &child in &others {
                state.dom.detach(child);
                state.dom.pin(child);
            }
            after = others;
        }
    }
    services.sort_by_key(|&(order, _)| order);
    // (its Team as the empty Teams gives it: nil)
    if let Some(player) = player {
        crate::services::teams::settle_local_player(engine, player, true);
    }
    Some(Load { services: services.into_iter().map(|(_, arrival)| arrival).collect(), after, player })
}

/// A staged client's load ([`stage`]), right after its ReplicatedFirst scripts started, in the frame they start (measured, 7 of
/// 8 takes; one Immediate take took two frames): service by service, the values its server gives it (each one's Changed: a 0.747
/// client fired Lighting's ClockTime and TimeOfDay, StarterPlayer's CameraMaxZoomDistance, the Workspace's Gravity, WorldPivot,
/// StreamingEnabled and Terrain, Players' PreferredPlayers), its attributes (none fired AttributeChanged), then its children, each
/// entering as a tree the server sends after the join does (DescendantAdded, the tagged instances' added signals, ChildAdded; a
/// Team in Teams gives the local player its Team; WaitForChild resumes). As the server's: no work-clock price (the join's copy
/// had none), no script starts (the boot queues them), and a tool's move is not the client's own.
pub fn load(engine: &Rc<Engine>, load: &Load) {
    let Some(endpoint) = engine.loopback() else { return };
    let muted = crate::scheduler::Muted::raise(&engine.state.borrow().sched.muted);
    endpoint.bridge.receiving.set(true);
    let reflection = &engine.reflection;
    for arrival in &load.services {
        {
            let hooks = engine.hooks.borrow();
            let mut state = engine.state.borrow_mut();
            for (name, value) in &arrival.values {
                core::raw_set(&mut state, reflection, &hooks, arrival.service, *name, value.clone());
            }
            if let Some(attributes) = &arrival.attributes {
                state.dom.at_mut(arrival.service).set_attributes(attributes.clone().into());
                crate::styles::attribute_changed(&mut state, arrival.service);
            }
        }
        for &child in &arrival.children {
            enter(engine, child, arrival.service);
        }
    }
    endpoint.bridge.receiving.set(false);
    drop(muted);
}

/// A staged client's arrivals after its DataModel's Loaded fired ([`stage`]): its player's StarterGear, then its Backpack (measured:
/// each one's ChildAdded after Loaded's handlers, in that order)
pub fn load_after(engine: &Rc<Engine>, load: &Load) {
    let (Some(endpoint), Some(player)) = (engine.loopback(), load.player) else { return };
    let muted = crate::scheduler::Muted::raise(&engine.state.borrow().sched.muted);
    endpoint.bridge.receiving.set(true);
    for &child in &load.after {
        enter(engine, child, player);
    }
    endpoint.bridge.receiving.set(false);
    drop(muted);
}

/// One of a load's children entering its parent, as a tree the server sends does ([`apply`]'s Tree), past a class's Parent lock
/// (Terrain, StarterPlayer's script folders: the engine's own move)
fn enter(engine: &Rc<Engine>, child: InstanceId, parent: InstanceId) {
    #[cfg(feature = "bundles")]
    crate::project::model_assets::before_parent(engine, child, parent);
    let hooks = engine.hooks.borrow();
    let mut state = engine.state.borrow_mut();
    if state.dom.get(child).is_some() {
        state.dom.unpin(child);
        let _ = core::set_parent_unlocked(&mut state, &engine.reflection, &hooks, child, Some(parent));
    }
}

/// A track's change on a linked engine (animation/mod.rs replicate): on the server, logged in its place among the frame's changes
/// when its Animator is in the replicated containers (it goes to the clients that see the Animator, but the one it came from:
/// [`route`]); on a client, sent to the server when the Animator is in the client's own character and is the server's (one the
/// client made, or one of another rig, plays for the client alone). Measured, Studio 0.747 sessions of a server and two clients, two
/// takes: a server's track on any rig plays on both clients, a client's on its own character on the server and the other client,
/// a client's on the server's rig or on another player's character on no other side
/// (tools/parity/probes/loopback/animation_replication*.luau).
pub(crate) fn track_changed(engine: &Engine, endpoint: &super::Endpoint, message: crate::animation::TrackMsg) {
    match endpoint.side {
        Side::Server => {
            let mut state = engine.state.borrow_mut();
            if state.dom.get(message.animator).is_none_or(|instance| instance.flags & flags::REPLICATED == 0) {
                return;
            }
            if let Some(log) = state.loopback_log.as_mut() {
                log.push(Change::Message(Msg::Track(Box::new(message)), To::View));
            }
        }
        Side::Client => {
            let bridge = &endpoint.bridge;
            if !bridge.joined.get() || bridge.ids.borrow().to_server.get(message.animator).is_none() {
                return;
            }
            let Some((_, me)) = bridge.player.get() else { return };
            let own = {
                let state = engine.state.borrow();
                let character = engine.reflection.name_id("Character").and_then(|name| state.dom.raw_get(me, name)).and_then(Value::as_instance);
                let mut at = state.dom.parent_of(message.animator);
                while let Some(node) = at.filter(|&node| Some(node) != character) {
                    at = state.dom.parent_of(node);
                }
                character.is_some() && at == character
            };
            if own {
                bridge.send(Side::Client, Msg::Track(Box::new(message)));
            }
        }
    }
}

/// A client's own instance that its server makes a copy of (services/tools.rs grip_arrived: a player's RightGrip, which its client
/// makes), before it enters the server's tree: paired with the client's `copy` on `bridge` and flagged as sent, so that client is
/// sent no tree of it and takes the server's later changes to it; the session's other clients lack it, and take it whole as it
/// enters ([`route`])
pub(crate) fn adopt(server: &Engine, bridge: &Bridge, id: InstanceId, copy: InstanceId) {
    bridge.ids.borrow_mut().pair(id, copy);
    let mut state = server.state.borrow_mut();
    state.dom.at_mut(id).flags |= flags::REPLICATED | flags::SENT;
    if let Some(endpoint) = server.loopback() {
        let others = endpoint.links.borrow().iter().fold(0, |bits, link| bits | link.bit.get()) & !bridge.bit.get();
        endpoint.hidden.borrow_mut().hide_tree(&state, id, others, Hidden::Lacks);
    }
}

/// The other side's track change arriving ([`track_changed`]): the copy here of its Animator plays it (animation/mod.rs receive); on
/// the server, as from the player of `bridge`'s client
pub(super) fn track(engine: &Rc<Engine>, endpoint: &Rc<super::Endpoint>, bridge: &Bridge, message: &crate::animation::TrackMsg) {
    let (animator, from) = match endpoint.side {
        Side::Client => (super::lazy::to_client(engine, endpoint, message.animator), None),
        Side::Server => (bridge.ids.borrow().to_server.get(message.animator), bridge.player.get().map(|(player, _)| player)),
    };
    if let Some(animator) = animator {
        crate::animation::receive(engine, animator, &message.asset, &message.op, from);
    }
}

/// Each player's PlayerGui on the server: (the player, its PlayerGui)
fn player_guis(server: &Engine) -> Vec<(InstanceId, InstanceId)> {
    let reflection = &server.reflection;
    let (Some(player_class), Some(gui_class)) = (reflection.class_id("Player"), reflection.class_id("PlayerGui")) else { return Vec::new() };
    let Some(players) = crate::services::find_service(server, server.world().game, "Players") else { return Vec::new() };
    let state = server.state.borrow();
    let mut out = Vec::new();
    for &player in state.dom.at(players).children.iter() {
        if state.dom.at(player).class != player_class {
            continue;
        }
        if let Some(gui) = state.dom.find_child_of_class(player, gui_class) {
            out.push((player, gui));
        }
    }
    out
}

/// The join's copy into one client ([`join`]); `private`: the PlayerGuis of the other players, which it is not sent (each of
/// their instances noted as one the client lacks: [`Hidden`])
#[allow(clippy::too_many_arguments)]
fn copy_into(server: &Engine, server_end: Option<&Endpoint>, joiner: &Joining, pairs: &[(&'static str, InstanceId, InstanceId)], ranks: &Ranks, filter: &Filter, excluded: &[InstanceId], private: &[InstanceId]) {
    let (client, bridge, server_player, client_player) = (joiner.client, joiner.bridge, joiner.server_player, joiner.client_player);
    let mut server_state = server.state.borrow_mut();
    let mut client_state = client.state.borrow_mut();
    let server_slots = server_state.dom.slot_count();
    client_state.dom.reserve(server_slots);
    crate::project::share_studio(&server_state, &mut client_state, client.world().game);
    let reflection = &client.reflection;
    let mut ids = bridge.ids.borrow_mut();
    ids.to_client.reserve(server_slots);
    ids.to_server.reserve(server_slots);
    let mut refs: Vec<(InstanceId, NameId, InstanceId)> = Vec::new();
    let mut attribute_refs: Vec<(InstanceId, Str, InstanceId)> = Vec::new();
    let mut created = 0u64;
    let mut keyed: Vec<(u64, InstanceId)> = Vec::new();
    let mut stack: Vec<(InstanceId, InstanceId)> = Vec::new();
    for &(name, service, copy) in pairs {
        ids.pair(service, copy);
        copy_values(&server_state, &mut client_state, reflection, filter, service, copy, false, (&mut refs, &mut attribute_refs), crate::services::tag_added);
        server_state.dom.at_mut(service).flags |= flags::SENT;
        if name == "Players" {
            push_players(&server_state, ranks, service, copy, server_player, &mut keyed, &mut stack);
        } else {
            push_joined(&server_state, ranks, service, copy, &mut keyed, &mut stack);
        }
        while let Some((node, parent)) = stack.pop() {
            if excluded.contains(&node) {
                continue;
            }
            if private.contains(&node) {
                if let Some(end) = server_end {
                    end.hidden.borrow_mut().hide_tree(&server_state, node, bridge.bit.get(), Hidden::Lacks);
                }
                continue;
            }
            let instance = server_state.dom.at(node);
            let (class, parent_of_node) = (instance.class, instance.parent);
            // the loopback player is the client's local one; its containers the client's of their class
            let paired = if node == server_player {
                Some(client_player)
            } else if instance.serial >= crate::dom::STARTING_SERIALS {
                // (what the client made of its own before the join, of what both sides hold from the start)
                client_state.dom.at(parent).children.iter().copied().find(|&child| {
                    let held = client_state.dom.at(child);
                    held.class == class && held.serial >= crate::dom::STARTING_SERIALS && ids.to_server.get(child).is_none()
                })
            } else if parent_of_node == Some(server_player) {
                client_state.dom.at(client_player).children.iter().copied().find(|&child| client_state.dom.at(child).class == class && ids.to_server.get(child).is_none())
            } else {
                None
            };
            let made = match paired {
                Some(existing) => existing,
                None => {
                    let made = if instance.serial >= crate::dom::STARTING_SERIALS {
                        core::create_starting(&mut client_state, reflection, class)
                    } else {
                        created += 1;
                        core::create(&mut client_state, reflection, class)
                    };
                    client_state.dom.attach(made, parent);
                    made
                }
            };
            ids.pair(node, made);
            copy_values(&server_state, &mut client_state, reflection, filter, node, made, paired.is_none(), (&mut refs, &mut attribute_refs), crate::services::tag_added);
            server_state.dom.at_mut(node).flags |= flags::SENT;
            push_joined(&server_state, ranks, node, made, &mut keyed, &mut stack);
        }
    }
    // instance values, once every copy is made: the client's copy, or nil for one it lacks
    for (copy, name, target) in refs {
        let value = ids.to_client.get(target).map_or(Value::Nil, Value::Instance);
        client_state.dom.at_mut(copy).store(name, value);
    }
    for (copy, name, target) in attribute_refs {
        set_attribute_ref(&mut client_state, copy, &name, ids.to_client.get(target));
    }
    // (the copies of the server's instances where bundles wait: the client's looks have the server import them)
    #[cfg(feature = "bundles")]
    {
        let waiting: Vec<InstanceId> = server_state.project.model_assets.waiting().collect();
        mirror_waiting(&server_state, &mut client_state, &ids, waiting.into_iter());
    }
    // (made in place with no hierarchy hook, tags and attributes too: the client's style pass takes the services' trees whole, its
    // next sound step the Playing Sounds)
    for &(_, _, copy) in pairs {
        crate::styles::attached(&mut client_state, copy);
    }
    crate::world::sound::joined(&mut client_state);
    bridge.stats.borrow_mut().created += created;
}

/// Why a server instance the session's clients have (flagged sent) is not in one client's view ([`HiddenTable`]): it was
/// only ever in another player's PlayerGui (the client has no copy), or it went there from the client's view (its copy is out
/// of the client's DataModel, as one out of the containers is, and what changed since did not reach it)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hidden {
    Lacks,
    Stale,
}

/// Per-instance visibility masks across all clients of a multi-client session (bit i = bridge with bit `1 << i`):
/// `(lacks, stale)` where `lacks & stale == 0`, removed when both become 0. Replaces per-bridge maps so visibility lookups
/// and hides during [`route`] are O(1) in the client count.
#[derive(Default)]
pub(super) struct HiddenTable {
    map: FxHashMap<InstanceId, (u64, u64)>,
}

impl HiddenTable {
    #[inline]
    pub(super) fn bits(&self, id: InstanceId) -> (u64, u64) {
        if self.map.is_empty() { (0, 0) } else { self.map.get(&id).copied().unwrap_or((0, 0)) }
    }

    #[inline]
    pub(super) fn lacks(&self, id: InstanceId) -> u64 {
        self.bits(id).0
    }

    #[inline]
    pub(super) fn any_bits(&self, id: InstanceId) -> u64 {
        let (lacks, stale) = self.bits(id);
        lacks | stale
    }

    #[inline]
    fn get_for(&self, id: InstanceId, bit: u64) -> Option<Hidden> {
        let (lacks, stale) = self.bits(id);
        if lacks & bit != 0 {
            Some(Hidden::Lacks)
        } else if stale & bit != 0 {
            Some(Hidden::Stale)
        } else {
            None
        }
    }

    #[inline]
    fn is_hidden_for(&self, id: InstanceId, bit: u64) -> bool {
        self.any_bits(id) & bit != 0
    }

    /// Sets `bits` to `Hidden::Lacks` for `id` (overwriting any previous state, for a new tree's nodes)
    #[inline]
    fn set_lacks(&mut self, id: InstanceId, bits: u64) {
        if bits == 0 {
            return;
        }
        let entry = self.map.entry(id).or_insert((0, 0));
        entry.0 |= bits;
        entry.1 &= !bits;
    }

    /// Notes `root` and what is below it as `why` hidden from the clients in `bits` (any client already noted keeps its state)
    pub(super) fn hide_tree(&mut self, state: &State, root: InstanceId, bits: u64, why: Hidden) {
        if bits == 0 {
            return;
        }
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            let Some(instance) = state.dom.get(node) else { continue };
            let entry = self.map.entry(node).or_insert((0, 0));
            let unset = bits & !(entry.0 | entry.1);
            match why {
                Hidden::Lacks => entry.0 |= unset,
                Hidden::Stale => entry.1 |= unset,
            }
            stack.extend(instance.children.iter().copied());
        }
    }

    /// Removes `bit` from `id`, returning why it was hidden for that client if it was
    fn take_for(&mut self, id: InstanceId, bit: u64) -> Option<Hidden> {
        let entry = self.map.get_mut(&id)?;
        let found = if entry.0 & bit != 0 {
            entry.0 &= !bit;
            Some(Hidden::Lacks)
        } else if entry.1 & bit != 0 {
            entry.1 &= !bit;
            Some(Hidden::Stale)
        } else {
            None
        };
        if entry.0 == 0 && entry.1 == 0 {
            self.map.remove(&id);
        }
        found
    }

    #[inline]
    fn remove(&mut self, id: InstanceId) {
        if !self.map.is_empty() {
            self.map.remove(&id);
        }
    }
}

/// An attribute's instance as the client holds it: its copy, or an InstanceHandle of none for one it lacks (measured, Studio
/// 0.748, a play session's server and client: an attribute holding an Instance or a handle of a server-only or parentless
/// instance reads as a handle of none on the client, set before the join and after;
/// tools/parity/probes/loopback/remote_instance_handles.luau)
fn attribute_ref(copy: Option<InstanceId>) -> Value {
    copy.map_or(Value::NoInstance, Value::Instance)
}

/// Gives a copy's attribute `name`, which holds the server's instance, the client's ([`attribute_ref`]), once every copy is made
fn set_attribute_ref(state: &mut State, copy: InstanceId, name: &Str, target: Option<InstanceId>) {
    if state.dom.at(copy).has_cold()
        && let Some(slot) = state.dom.at_mut(copy).cold_mut().attributes.own_mut().iter_mut().find(|(held, _)| held.as_bytes() == name.as_bytes())
    {
        slot.1 = attribute_ref(target);
    }
}

/// Copies an instance's name, replicated properties, attributes, tags and script source into its client copy
/// (properties and attributes holding instances are noted in `refs`, set once every copy is made)
/// (a `fresh` copy, made for it, takes them as one vector in the server's name order, as Clone gives a copy its own; a
/// paired one of the client's keeps what it has, a service's camera say; `tag` notes each of its tags: the join's
/// [`crate::services::tag_added`], a bundle import's copy [`crate::services::note_tag`], as the import itself notes them)
#[allow(clippy::too_many_arguments)]
fn copy_values(
    server: &State, client: &mut State, reflection: &Reflection, filter: &Filter, from: InstanceId, to: InstanceId, fresh: bool,
    (refs, attribute_refs): (&mut Vec<(InstanceId, NameId, InstanceId)>, &mut Vec<(InstanceId, Str, InstanceId)>), tag: fn(&mut State, InstanceId, &Str),
) {
    let source = server.dom.at(from);
    let class = source.class;
    let script = script_source(reflection, source);
    let mut props: Vec<(NameId, Value)> = Vec::with_capacity(source.props.len());
    let mut has_name = false;
    for (name, value) in source.props.iter() {
        if !filter.replicates(reflection, class, name) {
            continue;
        }
        if name == K::Name as NameId {
            has_name = true;
        }
        if let Some(target) = value.as_instance() {
            refs.push((to, name, target));
            continue;
        }
        if let Some(value) = super::wire::portable_property(reflection, class, name, value) {
            props.push((name, value));
        }
    }
    if class == server.sounds.sound_class() {
        crate::world::sound::put_read(server, class, from, &mut props);
    }
    let (attributes, tags) = if source.has_cold() {
        let cold = source.cold();
        let attributes: crate::dom::Attributes = if cold.attributes.is_empty() {
            Default::default()
        } else {
            cold.attributes.iter().filter_map(|(name, value)| super::wire::portable_attribute(value).map(|value| (name.clone(), value))).collect::<Vec<_>>().into()
        };
        for (name, value) in attributes.iter() {
            if let Value::Instance(target) = value {
                attribute_refs.push((to, name.clone(), *target));
            }
        }
        (attributes, cold.tags.clone())
    } else {
        (Default::default(), Default::default())
    };
    let json = source.flags & flags::JSON_MODULE;
    let (studio, studio_flags) = studio_of(source);
    let target = client.dom.at_mut(to);
    target.set_studio_node(studio);
    target.flags |= studio_flags;
    if fresh {
        target.props = crate::dom::Props::from(props);
    } else {
        for (name, value) in props {
            target.store(name, value);
        }
    }
    if !fresh || !attributes.is_empty() {
        target.set_attributes(attributes);
    }
    for tag in tags.iter() {
        if !target.cold().tags.contains(tag) {
            target.cold_mut().tags.push(tag.clone());
        }
    }
    target.flags |= json;
    if let Some(script) = script {
        target.cold_mut().script = Some(Box::new(script));
    }
    // (a paired copy's values changed in place: the spatial queries' broadphase reads it again, world/broadphase.rs)
    if !fresh {
        client.dom.note_written(to);
        client.dom.refresh_name(reflection, to);
    } else if has_name {
        client.dom.refresh_name(reflection, to);
    }
    if let Some(mesh) = crate::meshes_collision::binding(server, from) {
        crate::meshes_collision::receive(client, to, mesh);
    }
    for name in tags.iter() {
        tag(client, to, name);
    }
}

/// What source a client copy of a script gets: a LocalScript's, a ModuleScript's and a Client-context Script's, not a server
/// Script's
fn script_source(reflection: &Reflection, instance: &crate::dom::Instance) -> Option<crate::dom::ScriptSource> {
    if !instance.has_cold() {
        return None;
    }
    let script = instance.cold().script.as_deref()?;
    let class = &*reflection.class(instance.class).name;
    let runs_on_client = match class {
        "LocalScript" | "ModuleScript" => true,
        "Script" => {
            let client = reflection.enum_item("RunContext", "Client");
            reflection.name_id("RunContext").and_then(|name| instance.props.get(name)).and_then(Value::as_enum).is_some_and(|item| Some(item) == client)
        }
        _ => false,
    };
    runs_on_client.then(|| script.clone())
}

/// Sets or clears [`flags::REPLICATED`] on `root` and what is below it (an excluded instance and its subtree stay out)
pub(super) fn mark(state: &mut State, root: InstanceId, on: bool, excluded: &[InstanceId]) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if on && excluded.contains(&node) {
            continue;
        }
        let instance = state.dom.at_mut(node);
        if on {
            instance.flags |= flags::REPLICATED;
        } else {
            if instance.flags & flags::SENT != 0 {
                instance.flags |= flags::STALE;
            }
            instance.flags &= !flags::REPLICATED;
        }
        state.dom.at(node).children.copy_to(&mut stack);
    }
}

/// The server's hooks: a moved, written, attributed or tagged instance that replicates is logged for the frame's flush
/// ([`flush`]); each tests the instance's flag first, so a change elsewhere costs one test.
fn install(server: &Rc<Engine>, bridges: &[Rc<Bridge>], filter: Rc<Filter>, excluded: Vec<InstanceId>) {
    for bridge in bridges {
        *bridge.filter.borrow_mut() = Some(filter.clone());
    }
    // (what no class sends is not logged: an Animator's Transform writes, every joint of a rig a frame)
    let unsent = filter.names;
    let unsent_len = filter.names_len as usize;
    let mut hooks = server.hooks.borrow_mut();
    hooks.hierarchy_changed.push(Box::new(move |state, id, _old, new| {
        let was = state.dom.at(id).flags & flags::REPLICATED != 0;
        let now = new.is_some_and(|parent| state.dom.at(parent).flags & flags::REPLICATED != 0) && !excluded.contains(&id);
        if was != now {
            mark(state, id, now, &excluded);
        }
        let sent = state.dom.at(id).flags & flags::SENT != 0;
        if (was || now || sent) && state.loopback_log.is_some() {
            // (a copy the client has, taken out of the tree: kept until the frame's flush has sent its move or its Destroy, which an
            // instance no script holds would otherwise be freed before, the client's copy left in place: a spawn's old Backpack)
            let held = sent && new.is_none();
            if held {
                state.dom.pin(id);
            }
            let by = state.collection.tools.moved_by(id);
            if let Some(log) = state.loopback_log.as_mut() {
                log.push(Change::Moved { id, parent: new, inside: now, was, held, by });
            }
        }
    }));
    hooks.property_changed.push(Box::new(move |state, id, name| {
        // Test the per-instance REPLICATED bit FIRST so non-replicated writes return in one check.
        if state.dom.at(id).flags & flags::REPLICATED == 0
            || state.joints.placing()
            || state.styled_write
            || name == K::Parent as NameId
            || unsent[..unsent_len].contains(&name)
        {
            return;
        }
        let quiet = state.quiet_write;
        if let Some(log) = state.loopback_log.as_mut() {
            log.push(Change::Prop(id, name, quiet));
        }
    }));
    hooks.attribute_changed.push(Box::new(move |state, id, name| {
        if state.dom.at(id).flags & flags::REPLICATED == 0 {
            return;
        }
        if let Some(log) = state.loopback_log.as_mut() {
            log.push(Change::Attr(id, Str::from(name)));
        }
    }));
    // (an import kept for a client copy on its way stays when the server frees the instance: the copy takes it when its tree
    // arrives, and its Destroy follows; apply)
    match bridges {
        [bridge] => {
            let log = bridge.clone();
            // (a lone client's hidden table holds what is in the PlayerGuis of the players with no client: route)
            let server_end = server.loopback();
            hooks.instance_freed.push(Box::new(move |_, id| {
                if let Some(end) = &server_end {
                    end.hidden.borrow_mut().remove(id);
                }
                log.ids.borrow_mut().to_client.remove(id);
            }));
        }
        _ => {
            let logs = bridges.to_vec();
            let server_end = server.loopback();
            hooks.instance_freed.push(Box::new(move |_, id| {
                if let Some(end) = &server_end {
                    end.hidden.borrow_mut().remove(id);
                }
                for log in &logs {
                    log.ids.borrow_mut().to_client.remove(id);
                }
            }));
        }
    }
}

/// The client's hook: a copy it frees forgets its server instance
pub fn install_client(client: &Rc<Engine>, bridge: &Rc<Bridge>) {
    let ids = bridge.clone();
    client.hooks.borrow_mut().instance_freed.push(Box::new(move |state, id| {
        ids.ids.borrow_mut().to_server.remove(id);
        let _ = &state;
        #[cfg(feature = "bundles")]
        state.project.model_assets.set_remote(id, None);
    }));
}

/// The server's frame ended: its logged changes become messages, each read now, in the order first made, with its remote
/// messages in their places ([`Change`]); then the batch is sealed (bridge.rs).
pub fn flush(server: &Engine, bridge: &Bridge) {
    let _ = flush_and_seal(server, bridge);
}

/// [`flush`], returning whether a multi-client session already sealed every bridge (so the caller skips redundant server seals)
pub(super) fn flush_and_seal(server: &Engine, bridge: &Bridge) -> bool {
    let mut state = server.state.borrow_mut();
    let Some(mut log) = state.loopback_log.as_mut().filter(|log| !log.is_empty()).map(std::mem::take) else { return false };
    // (the copies held out of the tree for this flush let go once it is sealed, sent or not: see the hierarchy hook)
    let held: Vec<InstanceId> = if log.iter().any(|change| matches!(change, Change::Moved { held: true, .. })) {
        log.iter().filter_map(|change| match change {
            Change::Moved { id, held: true, .. } => Some(*id),
            _ => None,
        }).collect()
    } else {
        Vec::new()
    };
    let (routed, sealed) = flush_log(server, bridge, &mut state, &mut log);
    for id in held {
        state.dom.unpin(id);
    }
    // Reuse the log's allocation across frames (capped so a one-off burst does not linger)
    if let Some(slot) = state.loopback_log.as_mut()
        && slot.is_empty()
    {
        log.clear();
        if log.capacity() > 4096 {
            log.shrink_to(256);
        }
        *slot = log;
    }
    if routed {
        return true;
    }
    let Some(out) = sealed else { return false };
    drop(state);
    bridge.seal_with(Side::Server, out);
    true
}

/// [`flush_and_seal`]'s work on the frame's `log` (drained): whether a session's messages were routed, else the messages for a lone
/// client (none when it hears nothing)
fn flush_log(server: &Engine, bridge: &Bridge, state: &mut State, log: &mut Vec<Change>) -> (bool, Option<Vec<Msg>>) {
    // (the collision groups as they are now, if they changed since the last flush: sent in the place of the first change)
    let mut groups = crate::services::physics::flushed(server);
    // (a session of several clients: the frame's messages are made once, then each goes to the clients whose view it is in,
    // [`route`]; a lone client takes them all)
    let endpoint_ref = server.loopback.borrow();
    let endpoint = endpoint_ref.as_deref();
    let links = endpoint.map(|endpoint| endpoint.links.borrow());
    let several = links.as_ref().is_some_and(|links| links.len() > 1);
    // (a client cut off hears nothing more: the frame's changes go nowhere, loopback/mod.rs)
    let filter_ref = bridge.filter.borrow();
    let Some(filter) = filter_ref.as_deref().filter(|_| several || !bridge.cut.get()) else {
        crate::services::physics::flush_done(server);
        log.clear();
        return (false, None);
    };
    // (a lone client while the game holds another player, one a harness let in with no client of its own: its frame is routed by
    // view as a session's is, so that player's PlayerGui stays out of its view; one look at Players a frame otherwise)
    let routed = several || filter.players.and_then(|players| state.dom.get(players)).is_some_and(|players| players.children.len() > 1);
    // (how many of each instance's moves this batch still holds: its last one, when it was destroyed, is its destroy)
    let mut moves_left: FxHashMap<InstanceId, u32> = FxHashMap::default();
    for change in log.iter() {
        if let Change::Moved { id, .. } = change {
            *moves_left.entry(*id).or_default() += 1;
        }
    }
    // (a lone client with another player in Players, in a frame with no hierarchy moves: filter by the persistent view cache inline
    // and send straight on the lone bridge, skipping route, Shared, Rc and seal_shared; frames with moves or multi-client sessions
    // go through route for hidden-table transitions and shared batches)
    let lone_routed = !several && routed && moves_left.is_empty();
    let mut views_guard = if lone_routed {
        let live = if bridge.joined.get() && !bridge.left.get() && !bridge.cut.get() { bridge.bit.get() } else { 0 };
        if live == 0 {
            crate::services::physics::flush_done(server);
            log.clear();
            return (false, None);
        }
        endpoint.map(|endpoint| {
            let mut guard = endpoint.views.borrow_mut();
            let cache = guard.get_or_insert_with(|| Box::new(Views::default()));
            if let Some(links) = links.as_deref() {
                cache.prepare(state, filter, links, live);
            }
            guard
        })
    } else {
        None
    };
    let use_route = routed && !lone_routed;
    let session = links.as_ref().filter(|_| use_route);
    let mut tos: Vec<(usize, To)> = Vec::new();
    // (the messages of a client's own moves, by index, and its player: route sends them to the other clients)
    let mut by_client: Vec<(usize, InstanceId)> = Vec::new();
    let reflection = &server.reflection;
    let mut out: Vec<Msg> = if lone_routed { Vec::new() } else { Vec::with_capacity(log.len()) };
    let mut written: FxHashSet<(InstanceId, NameId)> = FxHashSet::default();
    let mut attributed: FxHashSet<(InstanceId, Str)> = FxHashSet::default();
    let mut tagged: FxHashSet<(InstanceId, Str)> = FxHashSet::default();
    // instances whose whole state went out this flush (made, or brought back): their later changes are in it
    let mut whole: FxHashSet<InstanceId> = FxHashSet::default();
    let mut writes = 0u64;
    let mut created = 0u64;
    let mut has_moves = false;
    // (property writes naming an instance that enters the containers later in this batch: each goes out right after that instance,
    // so the client finds the copy it names, as a 0.747 client finds a character the server sets before the model's parent)
    let mut late: Vec<(InstanceId, InstanceId, NameId, bool)> = Vec::new();
    {
        let mut lone_views = views_guard.as_mut().and_then(|guard| guard.as_deref_mut());
        let mut iter = log.drain(..);
        while let Some(change) = iter.next() {
            match change {
                Change::Message(message, to) => {
                    if let Some(views) = lone_views.as_deref_mut() {
                        match to {
                            To::Player(player) if views.player_mask(player) == 0 => continue,
                            To::View => match &message {
                                Msg::Fire { id, .. } if views.mask(state, *id) == 0 => continue,
                                _ => {}
                            },
                            _ => {}
                        }
                    }
                    // (a track's change goes to the clients that have its Animator, but for one sent whole in this batch, which brought
                    // its playing tracks along (enter_new), and the client it came from: route)
                    if let Msg::Track(track) = &message
                        && (whole.contains(&track.animator)
                            || !sent_and_replicated(state, track.animator)
                            || (session.is_none() && track.except.is_some() && track.except == bridge.player.get().map(|(player, _)| player))
                            || lone_views.as_deref_mut().is_some_and(|views| views.mask(state, track.animator) == 0))
                    {
                        continue;
                    }
                    if session.is_some() {
                        tos.push((out.len(), to));
                    }
                    out.push(message);
                }
                Change::Mesh(id) => {
                    if sent_and_replicated(state, id) && !whole.contains(&id)
                        && lone_views.as_deref_mut().is_none_or(|views| views.mask(state, id) != 0)
                        && let Some(binding) = crate::meshes_collision::binding(state, id) {
                        out.push(Msg::Mesh { id, binding });
                    }
                }
                Change::CollisionGroups => {
                    if let Some(snapshot) = groups.take() {
                        out.push(Msg::CollisionGroups(Box::new(snapshot)));
                    }
                }
                // (a WorldModel's own groups as they are now, in the place of their first change, to the copy the client has; one
                // sent whole in this flush took them with its tree)
                Change::WorldGroups(id) => {
                    if sent_and_replicated(state, id)
                        && lone_views.as_deref_mut().is_none_or(|views| views.mask(state, id) != 0)
                        && let Some(snapshot) = crate::services::physics::flushed_model(server, id)
                    {
                        out.push(Msg::WorldGroups { id, snapshot: Box::new(snapshot) });
                    }
                }
                Change::Moved { id, parent, inside, was, by, .. } => {
                    let left = moves_left.get_mut(&id).map_or(0, |count| {
                        *count -= 1;
                        *count
                    });
                    let before = out.len();
                    created += flush_move(server, state, reflection, filter, Step { id, parent, inside, was, last: left == 0 }, &moves_left, &mut out, &mut whole);
                    // (a client's own move: that client made it already)
                    if let Some(player) = by {
                        if session.is_some() {
                            by_client.extend((before..out.len()).map(|index| (index, player)));
                        } else if bridge.player.get().is_some_and(|(own, _)| own == player) {
                            out.truncate(before);
                        }
                    }
                    if !has_moves {
                        has_moves = out[before..].iter().any(|message| matches!(message, Msg::Parent { .. } | Msg::Detach { .. }));
                    }
                    if !late.is_empty() {
                        let state = &*state;
                        late.retain(|&(target, holder, name, quiet)| {
                            if !sent_and_replicated(state, target) {
                                return true;
                            }
                            out.push(Msg::Prop { id: holder, name, value: late_value(state, reflection, holder, name), quiet });
                            false
                        });
                    }
                }
                Change::Prop(id, name, quiet) => {
                    if whole.contains(&id) {
                        continue;
                    }
                    let Some(instance) = state.dom.get(id) else { continue };
                    let replicated = instance.flags & (flags::SENT | flags::REPLICATED) == flags::SENT | flags::REPLICATED
                        || (instance.flags & (flags::SENT | flags::REPLICATED) == flags::SENT && Some(instance.class) == filter.player);
                    if !replicated {
                        continue;
                    }
                    if let Some(views) = lone_views.as_deref_mut()
                        && views.mask_of_instance(state, id, instance) == 0
                    {
                        continue;
                    }
                    if written.is_empty() && iter.len() > 4 {
                        written.reserve(iter.len() + 1);
                    }
                    if !written.insert((id, name)) {
                        continue;
                    }
                    let class = instance.class;
                    if !filter.replicates(reflection, class, name) {
                        continue;
                    }
                    let value = state.dom.raw_get(id, name).and_then(|value| super::wire::portable_property(reflection, class, name, value)).unwrap_or(Value::Nil);
                    writes += 1;
                    if let Value::Instance(target) = value
                        && !sent_and_replicated(state, target)
                        && moves_left.get(&target).is_some_and(|&left| left > 0)
                    {
                        late.push((target, id, name, quiet));
                        continue;
                    }
                    if lone_routed && out.is_empty() {
                        out.reserve(iter.len() + 1);
                    }
                    out.push(Msg::Prop { id, name, value, quiet });
                }
                Change::Attr(id, name) => {
                    if whole.contains(&id) || !sent_and_replicated(state, id) {
                        continue;
                    }
                    if let Some(views) = lone_views.as_deref_mut()
                        && views.mask(state, id) == 0
                    {
                        continue;
                    }
                    if !attributed.insert((id, name.clone())) {
                        continue;
                    }
                    let value = state.dom.at(id).attribute(name.as_bytes()).and_then(super::wire::portable_attribute).unwrap_or(Value::Nil);
                    out.push(Msg::Attr { id, name, value });
                }
                Change::Tag(id, tag) => {
                    if whole.contains(&id) || !sent_and_replicated(state, id) {
                        continue;
                    }
                    if let Some(views) = lone_views.as_deref_mut()
                        && views.mask(state, id) == 0
                    {
                        continue;
                    }
                    if !tagged.insert((id, tag.clone())) {
                        continue;
                    }
                    let added = state.dom.at(id).cold().tags.contains(&tag);
                    out.push(Msg::Tag { id, tag, added });
                }
            }
        }
    }
    // (what still names an instance the client lacks goes out as it is: the client reads it as nil)
    for (_, holder, name, quiet) in late {
        out.push(Msg::Prop { id: holder, name, value: late_value(state, reflection, holder, name), quiet });
    }
    // (the WorldModels whose groups changed but which the client has no copy of: they log a marker again at their next change)
    crate::services::physics::flush_done(server);
    if let (Some(endpoint), Some(links)) = (endpoint, session) {
        let _ = (writes, created);
        route(server, endpoint, state, links.as_slice(), filter, out, tos, &by_client, has_moves);
        return (true, None);
    }
    if writes != 0 || created != 0 {
        let mut stats = bridge.stats.borrow_mut();
        stats.writes += writes;
        stats.created += created;
    }
    (false, (!out.is_empty()).then_some(out))
}

const NONE_ID: InstanceId = InstanceId { index: u32::MAX, generation: u32::MAX };
const VIEWS_CACHE_SIZE: usize = 64;
const VIEWS_CACHE_MASK: usize = VIEWS_CACHE_SIZE - 1;

/// Whose view a server instance is in, in a session of several clients ([`route`]) or a lone client with a Context.Join player:
/// every client's, or (inside a player's PlayerGui, the PlayerGui itself too) that player's client's alone (measured:
/// clients_private.luau). Persists on [`Endpoint`] across frames, invalidating its parent -> mask cache only when the DOM
/// `structure_version` or live client mask changes, so steady-state frames avoid per-frame setup and ancestor walks.
pub(super) struct Views {
    ready: bool,
    structure_version: u64,
    players: Option<InstanceId>,
    player: Option<ClassId>,
    gui: Option<ClassId>,
    live: u64,
    player_bits: [(InstanceId, u64); 64],
    player_count: usize,
    last_parent: InstanceId,
    last_mask: u64,
    cache: [(InstanceId, u64); VIEWS_CACHE_SIZE],
    /// Scratch per-client `(count, created, writes)` for [`route`] when a frame has partial-mask messages
    per: [(usize, u64, u64); 64],
}

impl Default for Views {
    fn default() -> Self {
        Views {
            ready: false,
            structure_version: 0,
            players: None,
            player: None,
            gui: None,
            live: 0,
            player_bits: [(NONE_ID, 0); 64],
            player_count: 0,
            last_parent: NONE_ID,
            last_mask: 0,
            cache: [(NONE_ID, 0); VIEWS_CACHE_SIZE],
            per: [(0, 0, 0); 64],
        }
    }
}

impl Views {
    #[inline]
    fn prepare(&mut self, state: &State, filter: &Filter, links: &[Rc<Bridge>], live: u64) {
        let version = state.dom.structure_version;
        if self.ready && self.live == live && self.players == filter.players {
            if self.structure_version != version {
                self.structure_version = version;
                self.last_parent = NONE_ID;
                self.cache.fill((NONE_ID, 0));
            }
            return;
        }
        self.ready = true;
        self.structure_version = version;
        self.players = filter.players;
        self.player = filter.player;
        self.gui = filter.gui;
        self.live = live;
        self.player_count = 0;
        for link in links {
            let bit = link.bit.get() & live;
            if bit != 0
                && let Some((player, _)) = link.player.get()
            {
                self.player_bits[self.player_count] = (player, bit);
                self.player_count += 1;
            }
        }
        self.last_parent = NONE_ID;
        self.last_mask = live;
        self.cache.fill((NONE_ID, 0));
    }

    #[inline]
    fn player_mask(&self, player: InstanceId) -> u64 {
        for &(held, bit) in &self.player_bits[..self.player_count] {
            if held == player {
                return bit;
            }
        }
        0
    }

    /// Mask of `node` itself (including when `node` is a PlayerGui directly under a Player in Players)
    fn node_mask(&mut self, state: &State, id: InstanceId) -> u64 {
        let slot = (id.index as usize) & VIEWS_CACHE_MASK;
        let cached = self.cache[slot];
        if cached.0 == id {
            return cached.1;
        }
        let mut below: Option<InstanceId> = None;
        let mut at = Some(id);
        let mut owner = None;
        while let Some(node) = at {
            let Some(instance) = state.dom.get(node) else { break };
            if instance.parent.is_some() && instance.parent == self.players && Some(instance.class) == self.player {
                owner = below.filter(|&child| Some(state.dom.at(child).class) == self.gui).map(|_| node);
                break;
            }
            below = Some(node);
            at = instance.parent;
        }
        let mask = match owner {
            None => self.live,
            Some(player) => self.player_mask(player),
        };
        self.cache[slot] = (id, mask);
        mask
    }

    /// The node range of the PlayerGui a [`Msg::Tree`] of a Player coming into Players holds (its root's child, with what is below
    /// it): (its index, the index after its subtree)
    fn gui_in_player_tree(&self, parent: InstanceId, nodes: &[Node]) -> Option<(usize, usize)> {
        if Some(parent) != self.players || nodes.first().is_none_or(|root| Some(root.class) != self.player) {
            return None;
        }
        let from = nodes.iter().position(|node| node.parent == Some(0) && Some(node.class) == self.gui)?;
        // (GetDescendants' order: its subtree runs up to the first node whose parent comes before it)
        let to = nodes[from + 1..].iter().position(|node| node.parent.is_none_or(|at| (at as usize) < from)).map_or(nodes.len(), |at| from + 1 + at);
        Some((from, to))
    }

    /// The clients (bits of `links`, among `live`) whose view `id` (already fetched as `instance`) is in
    #[inline]
    fn mask_of_instance(&mut self, state: &State, id: InstanceId, instance: &crate::dom::Instance) -> u64 {
        if Some(instance.class) != self.gui {
            let Some(parent) = instance.parent else { return self.live };
            if parent == self.last_parent {
                return self.last_mask;
            }
            let mask = self.node_mask(state, parent);
            self.last_parent = parent;
            self.last_mask = mask;
            return mask;
        }
        self.node_mask(state, id)
    }

    /// The clients (bits of `links`, among `live`) whose view `id` is in
    #[inline]
    fn mask(&mut self, state: &State, id: InstanceId) -> u64 {
        let Some(instance) = state.dom.get(id) else { return self.live };
        self.mask_of_instance(state, id, instance)
    }
}

/// A server frame's messages in a session of several clients ([`flush`]), each to the clients whose view it is in: a remote
/// message to whom it was sent (`tos`: by its place in `out`), a change of an instance to the clients that see the instance
/// ([`Views`]: another player's PlayerGui is out of a client's view, as ServerStorage is). An instance that goes out of a
/// client's view (into another player's PlayerGui) leaves that client's DataModel as one going out of the containers does, and
/// what changes while it is out does not reach it; one coming into its view arrives as one coming back into the containers (a
/// copy it holds) or as a new one (one only ever in another player's PlayerGui) ([`reveal`]; measured, a 0.747 session of two
/// clients: clients_private.luau). The list is made once and shared ([`super::bridge::Shared`]); each bridge seals it with
/// its count. `by_client`: the messages of a client's own moves, by index, with its player, which they do not go to.
#[allow(clippy::too_many_arguments)]
fn route(server: &Engine, endpoint: &Endpoint, state: &State, links: &[Rc<Bridge>], filter: &Filter, out: Vec<Msg>, tos: Vec<(usize, To)>, by_client: &[(usize, InstanceId)], moves: bool) {
    let reflection = &server.reflection;
    let live = links.iter().filter(|link| link.joined.get() && !link.left.get() && !link.cut.get()).fold(0u64, |mask, link| mask | link.bit.get());
    let mut views_guard = endpoint.views.borrow_mut();
    let views = views_guard.get_or_insert_with(|| Box::new(Views::default()));
    views.prepare(state, filter, links, live);
    let mut hidden = endpoint.hidden.borrow_mut();
    let mut shared: super::bridge::Shared = Vec::with_capacity(out.len());
    let mut all_count = 0usize;
    let mut all_created = 0u64;
    let mut all_writes = 0u64;
    let mut has_partial = false;
    let link_count = links.len();
    let mut push = |shared: &mut super::bridge::Shared, per: &mut [(usize, u64, u64); 64], mask: u64, message: Msg| {
        if mask == 0 {
            return;
        }
        let (created, writes) = match &message {
            Msg::Tree { nodes, .. } => (nodes.len() as u64, 0),
            Msg::Prop { .. } => (0, 1),
            _ => (0, 0),
        };
        if mask == live {
            all_count += 1;
            all_created += created;
            all_writes += writes;
        } else {
            if !has_partial {
                per[..link_count].fill((0, 0, 0));
                has_partial = true;
            }
            let mut bits = mask;
            while bits != 0 {
                let slot = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let entry = &mut per[slot];
                entry.0 += 1;
                entry.1 += created;
                entry.2 += writes;
            }
        }
        shared.push((mask, message));
    };
    let mut to_idx = 0usize;
    let mut by_idx = 0usize;
    let all = live;
    for (index, message) in out.into_iter().enumerate() {
        let to = if to_idx < tos.len() && tos[to_idx].0 == index {
            let to = tos[to_idx].1;
            to_idx += 1;
            Some(to)
        } else {
            None
        };
        // (a client's own move goes to the others)
        let live = if by_idx < by_client.len() && by_client[by_idx].0 == index {
            by_idx += 1;
            all & !views.player_mask(by_client[by_idx - 1].1)
        } else {
            all
        };
        if let Some(to @ (To::All | To::Player(_))) = to {
            let mask = match to {
                To::Player(player) => views.player_mask(player),
                _ => live,
            };
            push(&mut shared, &mut views.per, mask, message);
            continue;
        }
        // (a player coming into Players brings its PlayerGui, which its own client alone sees: the others take the tree without it
        // and lack what is in it, a player with no client of its own (a harness's Context.Join) its own to none)
        if let Msg::Tree { parent, nodes, groups } = &message
            && let Some((from, to)) = views.gui_in_player_tree(*parent, nodes)
        {
            let mut mask = views.mask(state, *parent);
            if moves {
                mask &= !hidden.any_bits(*parent);
            }
            let owner = mask & views.player_mask(nodes[0].id);
            let others = mask & !owner;
            for node in nodes {
                hidden.set_lacks(node.id, live & !mask);
            }
            for node in &nodes[from..to] {
                hidden.set_lacks(node.id, others);
            }
            let without = (others != 0).then(|| without_subtree(*parent, nodes, groups, from, to));
            push(&mut shared, &mut views.per, owner, message);
            if let Some(without) = without {
                push(&mut shared, &mut views.per, others, without);
            }
            continue;
        }
        let mask = match &message {
            Msg::CollisionGroups(_) => live,
            Msg::Tree { parent, nodes, .. } => {
                let mut mask = views.mask(state, *parent);
                if moves {
                    mask &= !hidden.any_bits(*parent);
                }
                // (the clients it does not reach lack it: it reaches them whole if it comes into their view)
                let lacking = live & !mask;
                if lacking != 0 {
                    for node in nodes {
                        hidden.set_lacks(node.id, lacking);
                    }
                }
                mask
            }
            &Msg::Parent { id, parent } => {
                let after = match parent {
                    Some(parent) => {
                        let mask = views.mask(state, parent);
                        if moves { mask & !hidden.any_bits(parent) } else { mask }
                    }
                    None => live,
                };
                let (lacks, stale) = hidden.bits(id);
                let hid = lacks | stale;
                let stayed = live & !hid & after;
                let leaving = live & !hid & !after;
                let entering = live & hid & after;
                push(&mut shared, &mut views.per, stayed, message);
                if leaving != 0 {
                    // (out of its view: its copy leaves its DataModel, as for a move out of the containers)
                    push(&mut shared, &mut views.per, leaving, Msg::Parent { id, parent: None });
                    hidden.hide_tree(state, id, leaving, Hidden::Stale);
                }
                if entering != 0
                    && let Some(parent) = parent
                {
                    let mut messages = Vec::new();
                    let mut bits = entering;
                    while bits != 0 {
                        let slot = bits.trailing_zeros();
                        let bit = 1u64 << slot;
                        bits &= bits - 1;
                        messages.clear();
                        reveal(server, state, reflection, filter, &mut hidden, bit, id, parent, &mut messages);
                        for revealed in messages.drain(..) {
                            push(&mut shared, &mut views.per, bit, revealed);
                        }
                    }
                }
                continue;
            }
            &Msg::Detach { id } => {
                let mask = views.mask(state, id);
                if moves { mask & !hidden.any_bits(id) } else { mask }
            }
            Msg::Prop { id, .. } | Msg::Mesh { id, .. } | Msg::Attr { id, .. } | Msg::Attributes { id, .. } | Msg::Tag { id, .. } | Msg::WorldGroups { id, .. } | Msg::Fire { id, .. } => {
                let mask = views.mask(state, *id);
                if moves { mask & !hidden.any_bits(*id) } else { mask }
            }
            &Msg::Destroy { id } => {
                // (a client whose view it is out of has its copy destroyed all the same, as one out of the containers is)
                live & !hidden.lacks(id)
            }
            // (to the clients that see its Animator, but the one whose track it is a copy of)
            Msg::Track(track) => {
                let mask = views.mask(state, track.animator);
                let mask = if moves { mask & !hidden.any_bits(track.animator) } else { mask };
                track.except.map_or(mask, |player| mask & !views.player_mask(player))
            }
            Msg::Event { .. } | Msg::Invoke { .. } | Msg::Return { .. } | Msg::Tool { .. } => live,
        };
        push(&mut shared, &mut views.per, mask & !(all & !live), message);
    }
    drop(hidden);
    // each client's counts: its messages, the instances it was sent, the writes
    let shared = Rc::new(shared);
    for link in links {
        let bit = link.bit.get();
        let slot = bit.trailing_zeros() as usize;
        let is_live = live & bit != 0;
        let (p_count, p_created, p_writes) = if has_partial { views.per[slot] } else { (0, 0, 0) };
        let count = p_count + if is_live { all_count } else { 0 };
        let created = p_created + if is_live { all_created } else { 0 };
        let writes = p_writes + if is_live { all_writes } else { 0 };
        if created != 0 || writes != 0 {
            let mut stats = link.stats.borrow_mut();
            stats.writes += writes;
            stats.created += created;
        }
        link.seal_shared(&shared, count);
    }
}

/// A [`Msg::Tree`] under `parent` of `nodes` without those in `from..to` (a subtree: [`Views::gui_in_player_tree`]), the indices
/// after it moved up
fn without_subtree(parent: InstanceId, nodes: &[Node], groups: &[(u32, crate::services::physics::Snapshot)], from: usize, to: usize) -> Msg {
    let gap = (to - from) as u32;
    let shift = |at: u32| if at as usize >= to { at - gap } else { at };
    let nodes = nodes[..from].iter().chain(&nodes[to..]).map(|node| Node { parent: node.parent.map(shift), ..node.clone() }).collect();
    let groups = groups.iter().filter(|(at, _)| !(from..to).contains(&(*at as usize))).map(|(at, snapshot)| (shift(*at), snapshot.clone())).collect();
    Msg::Tree { parent, nodes, groups }
}

/// What one client gets of the server's `id`, coming into its view under `parent` (out of another player's PlayerGui), as it
/// is now: a new tree for one it lacks (what below it the client holds a copy of comes back after it), or for a copy it holds,
/// what a copy coming back into the containers takes ([`re_enter`]'s whole state), then each of its children in turn.
/// `hidden`: the session's table; `bit`: the client's bit (what comes into view clears it).
#[allow(clippy::too_many_arguments)]
fn reveal(server: &Engine, state: &State, reflection: &Reflection, filter: &Filter, hidden: &mut HiddenTable, bit: u64, id: InstanceId, parent: InstanceId, out: &mut Vec<Msg>) {
    let Some(why) = hidden.take_for(id, bit) else {
        out.push(Msg::Parent { id, parent: Some(parent) });
        return;
    };
    match why {
        Hidden::Lacks => {
            let mut nodes: Vec<Node> = Vec::new();
            let mut known: Vec<(InstanceId, InstanceId)> = Vec::new();
            let mut stack: Vec<(InstanceId, Option<u32>)> = vec![(id, None)];
            while let Some((node, at)) = stack.pop() {
                let Some(instance) = state.dom.get(node) else { continue };
                if node != id && instance.flags & flags::REPLICATED == 0 {
                    continue;
                }
                if node != id && hidden.get_for(node, bit) == Some(Hidden::Stale) {
                    if let Some(at) = at {
                        known.push((node, nodes[at as usize].id));
                    }
                    continue;
                }
                hidden.take_for(node, bit);
                let index = nodes.len() as u32;
                nodes.push(node_of(state, reflection, filter, node, at));
                stack.extend(instance.children.iter().rev().map(|&child| (child, Some(index))));
            }
            let groups = crate::services::physics::sent_models(server, nodes.iter().map(|node| node.id)).into_boxed_slice();
            out.push(Msg::Tree { parent, nodes, groups });
            for (node, node_parent) in known {
                reveal(server, state, reflection, filter, hidden, bit, node, node_parent, out);
            }
        }
        Hidden::Stale => {
            out.push(Msg::Detach { id });
            whole_state(state, reflection, filter, id, out);
            out.push(Msg::Parent { id, parent: Some(parent) });
            let children: Vec<InstanceId> = state.dom.at(id).children.iter().copied().filter(|&child| state.dom.at(child).flags & flags::REPLICATED != 0).collect();
            for child in children {
                if hidden.is_hidden_for(child, bit) {
                    reveal(server, state, reflection, filter, hidden, bit, child, id, out);
                }
            }
        }
    }
}

/// What a client copy coming back into the containers takes of its instance, before it enters (measured, a 0.747 session's
/// clients, clients_private.luau, an instance back from ServerStorage and from another player's PlayerGui alike): each
/// replicated property (a changed one's Changed fires, before the AncestryChanged of the entry), and the server's attributes in
/// place of the copy's, the client's own gone, with no AttributeChanged
fn whole_state(state: &State, reflection: &Reflection, filter: &Filter, id: InstanceId, out: &mut Vec<Msg>) {
    if let Some(binding) = crate::meshes_collision::binding(state, id) { out.push(Msg::Mesh { id, binding }); }
    let class = state.dom.at(id).class;
    for (name, value) in state.dom.at(id).props.iter() {
        if filter.replicates(reflection, class, name)
            && let Some(value) = super::wire::portable_property(reflection, class, name, value)
        {
            out.push(Msg::Prop { id, name, value, quiet: false });
        }
    }
    let attributes: Vec<(Str, Value)> = state.dom.at(id).cold().attributes.iter().filter_map(|(name, value)| super::wire::portable_attribute(value).map(|value| (name.clone(), value))).collect();
    out.push(Msg::Attributes { id, attributes });
}

/// A property's value as it goes out now (flush_and_seal's writes held back for the instance they name)
fn late_value(state: &State, reflection: &Reflection, id: InstanceId, name: NameId) -> Value {
    let class = state.dom.at(id).class;
    state.dom.raw_get(id, name).and_then(|value| super::wire::portable_property(reflection, class, name, value)).unwrap_or(Value::Nil)
}

/// An instance the client has a copy of (or will, from a message already sealed) that replicates now
#[inline]
fn sent_and_replicated(state: &State, id: InstanceId) -> bool {
    state.dom.get(id).is_some_and(|instance| instance.flags & (flags::SENT | flags::REPLICATED) == flags::SENT | flags::REPLICATED)
}

/// One logged move ([`Change::Moved`]); `last`: the batch holds no later move of the instance
struct Step {
    id: InstanceId,
    parent: Option<InstanceId>,
    inside: bool,
    was: bool,
    last: bool,
}

/// What one move of an instance comes to, in its place (every move of a frame arrives: Studio 0.747,
/// replication_same_frame_moves.luau): a tree the client makes (a new instance entering, at the parent this move gave it), a
/// move of the client's copy within the containers or out of them, the copy coming back ([`re_enter`]), a destroy (the
/// destroyed instance's last move), or nothing (a move out of the containers the whole time, or of what the client never had).
/// Returns how many instances it made.
#[allow(clippy::too_many_arguments)]
fn flush_move(server: &Engine, state: &mut State, reflection: &Reflection, filter: &Filter, step: Step, pending: &Pending, out: &mut Vec<Msg>, whole: &mut FxHashSet<InstanceId>) -> u64 {
    let id = step.id;
    let Some(instance) = state.dom.get(id) else { return 0 };
    let sent = instance.flags & flags::SENT != 0;
    if instance.flags & flags::DESTROYED != 0 && step.last {
        if sent {
            out.push(Msg::Destroy { id });
        }
        return 0;
    }
    match (step.inside, sent) {
        (true, false) => {
            let Some(parent) = step.parent else { return 0 };
            enter_new(server, state, reflection, filter, id, parent, pending, out, whole)
        }
        (true, true) if step.was => {
            out.push(Msg::Parent { id, parent: step.parent });
            0
        }
        (true, true) => match step.parent {
            Some(parent) => re_enter(server, state, reflection, filter, id, parent, pending, out, whole),
            None => 0,
        },
        (false, true) if step.was => {
            out.push(Msg::Parent { id, parent: None });
            0
        }
        _ => 0,
    }
}

/// How many moves of each instance the batch holds after the one being sealed
type Pending = FxHashMap<InstanceId, u32>;

/// Whether `node` (below an instance entering the containers) goes with it: not when a later move of the batch is its own (it
/// came under it after this move, and that move sends it); else its flag says so while the instance is still in the
/// containers when the batch is sealed, and one that left again in the same frame takes its whole subtree (flags cleared)
fn goes_along(state: &State, node: InstanceId, flagged: bool, pending: &Pending) -> bool {
    (!flagged || state.dom.at(node).flags & flags::REPLICATED != 0) && pending.get(&node).is_none_or(|&count| count == 0)
}

/// A new instance entering the containers under `parent`: the client makes its tree; what the client already has below it
/// (moved in while it was out of them) is not in the tree and comes back after it ([`re_enter`]). Returns how many it made.
#[allow(clippy::too_many_arguments)]
fn enter_new(server: &Engine, state: &mut State, reflection: &Reflection, filter: &Filter, id: InstanceId, parent: InstanceId, pending: &Pending, out: &mut Vec<Msg>, whole: &mut FxHashSet<InstanceId>) -> u64 {
    let mut known: Vec<(InstanceId, InstanceId)> = Vec::new();
    let nodes = tree_of(state, reflection, filter, id, whole, pending, &mut known);
    let mut made = nodes.len() as u64;
    let groups = crate::services::physics::sent_models(server, nodes.iter().map(|node| node.id)).into_boxed_slice();
    // (an Animator in it brings the tracks it plays: animation/mod.rs carried)
    let animators: Vec<InstanceId> = nodes.iter().filter(|node| Some(node.class) == filter.animator).map(|node| node.id).collect();
    let tracks = if animators.is_empty() { Vec::new() } else { crate::animation::carried(server, state, |animator| animators.contains(&animator)) };
    out.push(Msg::Tree { parent, nodes, groups });
    out.extend(tracks.into_iter().map(|track| Msg::Track(Box::new(track))));
    for (node, node_parent) in known {
        made += re_enter(server, state, reflection, filter, node, node_parent, pending, out, whole);
    }
    made
}

/// An instance the client has a copy of coming back into the containers under `parent` (in the frame it left or later): a
/// client takes the tree as one it knows (Studio 0.747, replication_reentry_tree.luau). Each instance of it, from the top, in
/// GetDescendants' order: its copy's children leave it (`Detach`), it enters under its parent, then its children (as the
/// server has them now) do the same in turn; a child the client has no copy of (made while it was out) arrives as a new tree
/// in its place. A child the server took out meanwhile stays out (its move then never arrived), and one moved elsewhere in the
/// tree enters there. Each copy takes what changed while it was out after it enters; the WorldModels coming back take their
/// groups before the first message. Returns how many instances the client made.
#[allow(clippy::too_many_arguments)]
fn re_enter(server: &Engine, state: &mut State, reflection: &Reflection, filter: &Filter, id: InstanceId, parent: InstanceId, pending: &Pending, out: &mut Vec<Msg>, whole: &mut FxHashSet<InstanceId>) -> u64 {
    let flagged = state.dom.at(id).flags & flags::REPLICATED != 0;
    let at = out.len();
    let mut groups: Vec<Msg> = Vec::new();
    let mut made = 0;
    let mut stack = vec![(id, parent)];
    while let Some((node, node_parent)) = stack.pop() {
        let flags_now = state.dom.at(node).flags;
        if flags_now & flags::SENT == 0 {
            made += enter_new(server, state, reflection, filter, node, node_parent, pending, out, whole);
            continue;
        }
        out.push(Msg::Detach { id: node });
        // (a copy that missed changes takes the instance's whole state before it enters: whole_state)
        if flags_now & flags::STALE != 0 {
            state.dom.at_mut(node).flags &= !flags::STALE;
            whole.insert(node);
            whole_state(state, reflection, filter, node, out);
            groups.extend(crate::services::physics::sent_models(server, std::iter::once(node)).into_iter().map(|(_, snapshot)| Msg::WorldGroups { id: node, snapshot: Box::new(snapshot) }));
        }
        out.push(Msg::Parent { id: node, parent: Some(node_parent) });
        stack.extend(state.dom.at(node).children.iter().rev().filter(|&&child| goes_along(state, child, flagged, pending)).map(|&child| (child, node)));
    }
    out.splice(at..at, groups);
    made
}

/// Instance `id` as a client copy is made of it (`parent`: its parent's index among the nodes made with it)
fn node_of(state: &State, reflection: &Reflection, filter: &Filter, id: InstanceId, parent: Option<u32>) -> Node {
    let instance = state.dom.at(id);
    let class = instance.class;
    // (in name order, as the instance stores them: the client's copy takes the vector as it is)
    let mut props: Vec<(NameId, Value)> = Vec::with_capacity(instance.props.len());
    for (name, value) in instance.props.iter() {
        if filter.replicates(reflection, class, name)
            && let Some(value) = super::wire::portable_property(reflection, class, name, value)
        {
            props.push((name, value));
        }
    }
    if filter.sound == Some(class) {
        crate::world::sound::put_read(state, class, id, &mut props);
    }
    let has_cold = instance.has_cold();
    let (attributes, tags) = if has_cold {
        let cold = instance.cold();
        let attributes = if cold.attributes.is_empty() {
            Vec::new()
        } else {
            cold.attributes.iter().filter_map(|(name, value)| super::wire::portable_attribute(value).map(|value| (name.clone(), value))).collect()
        };
        let tags = if cold.tags.is_empty() { Vec::new() } else { cold.tags.iter().cloned().collect() };
        (attributes, tags)
    } else {
        (Vec::new(), Vec::new())
    };
    let (studio, studio_flags) = studio_of(instance);
    Node {
        id,
        class,
        parent,
        props,
        attributes,
        tags,
        source: if has_cold { script_source(reflection, instance) } else { None },
        mesh: crate::meshes_collision::binding(state, id),
        json: instance.flags & flags::JSON_MODULE != 0,
        studio,
        studio_flags,
        waits: waiting_keys(state, id),
    }
}

/// The keys of the bundles that wait at the server's `id` (none without bundles)
fn waiting_keys(state: &State, id: InstanceId) -> Vec<String> {
    #[cfg(feature = "bundles")]
    {
        if state.project.model_assets.idle() {
            return Vec::new();
        }
        return state.project.model_assets.waiting_keys(id).cloned().unwrap_or_default();
    }
    #[cfg(not(feature = "bundles"))]
    {
        let _ = (state, id);
        Vec::new()
    }
}

/// What an import made below `original` (the subtrees `made`) as it is now, for a client copy of `original` still on its way
/// ([`Deferred`]): `original` itself, the subtrees in GetDescendants' order, their WorldModels' groups, what it took out
pub(super) fn snapshot_import(server: &Engine, filter: &Filter, original: InstanceId, made: &[InstanceId], removed: Vec<InstanceId>) -> super::bridge::Deferred {
    let reflection = &server.reflection;
    let (root, nodes) = {
        let state = server.state.borrow();
        let root = node_of(&state, reflection, filter, original, None);
        let mut nodes: Vec<Node> = Vec::new();
        let mut stack: Vec<(InstanceId, Option<u32>)> = made.iter().rev().map(|&made| (made, None)).collect();
        while let Some((id, parent)) = stack.pop() {
            if state.dom.get(id).is_none() {
                continue;
            }
            let index = nodes.len() as u32;
            nodes.push(node_of(&state, reflection, filter, id, parent));
            stack.extend(state.dom.at(id).children.iter().rev().map(|&child| (child, Some(index))));
        }
        (root, nodes)
    };
    let groups = crate::services::physics::sent_models(server, nodes.iter().map(|node| node.id));
    super::bridge::Deferred { root, nodes, groups, removed }
}

/// A client copy that arrived in a tree takes what a bundle import made below its server instance while the tree was on its
/// way, as it was at the import ([`Deferred`]), before the tree enters: what the import took out leaves the copy, a copy that
/// stood for the bundle's root takes its class and values, and the import's instances are made below it. Returns how many.
fn take_deferred(client: &Engine, bridge: &Bridge, copy: InstanceId, deferred: super::bridge::Deferred) -> u64 {
    let super::bridge::Deferred { mut root, mut nodes, groups, removed } = deferred;
    let reflection = &client.reflection;
    let mut refs: Vec<(InstanceId, NameId, InstanceId)> = Vec::new();
    let mut attribute_refs: Vec<(InstanceId, Str, InstanceId)> = Vec::new();
    let mut made: Vec<InstanceId> = Vec::with_capacity(nodes.len());
    {
        let mut state = client.state.borrow_mut();
        let mut ids = bridge.ids.borrow_mut();
        // (with no event, as on the server: copy_import)
        for &child in &removed {
            if let Some(child) = ids.to_client.get(child)
                && state.dom.get(child).is_some_and(|instance| instance.parent == Some(copy))
            {
                state.dom.detach(child);
            }
        }
        let placeholder = state.dom.at(copy).has(flags::BUNDLE_ROOT);
        if placeholder {
            state.dom.set_class(reflection, copy, root.class);
            let kept = root.studio_flags;
            fill_copy(&mut state, copy, &mut root, (&mut refs, &mut attribute_refs));
            state.dom.at_mut(copy).flags &= !((flags::STUDIO_ONLY | flags::BUNDLE_ROOT) & !kept);
            state.dom.refresh_name(reflection, copy);
            state.dom.note_written(copy);
        }
        for node in nodes.iter_mut() {
            let made_copy = core::create(&mut state, reflection, node.class);
            fill_copy(&mut state, made_copy, node, (&mut refs, &mut attribute_refs));
            state.dom.refresh_name(reflection, made_copy);
            state.dom.attach(made_copy, node.parent.map_or(copy, |index| made[index as usize]));
            ids.pair(node.id, made_copy);
            made.push(made_copy);
        }
        for (node, &made_copy) in nodes.iter().zip(&made) {
            for tag in &node.tags {
                crate::services::tag_added(&mut state, made_copy, tag);
            }
        }
        if placeholder {
            for tag in &root.tags {
                crate::services::tag_added(&mut state, copy, tag);
            }
        }
        for (holder, name, target) in refs {
            let value = ids.to_client.get(target).map_or(Value::Nil, Value::Instance);
            state.dom.at_mut(holder).store(name, value);
        }
        for (holder, name, target) in attribute_refs {
            set_attribute_ref(&mut state, holder, &name, ids.to_client.get(target));
        }
        for &made_copy in &made {
            crate::world::joints::made_in_place(&mut state, reflection, made_copy);
        }
        if placeholder {
            crate::world::joints::made_in_place(&mut state, reflection, copy);
        }
        #[cfg(feature = "bundles")]
        state.project.model_assets.set_remote(copy, Some(std::mem::take(&mut root.waits)));
    }
    for (index, snapshot) in groups {
        if let Some(&made_copy) = made.get(index as usize) {
            crate::services::physics::apply_model_snapshot(client, made_copy, snapshot);
        }
    }
    let count = made.len() as u64;
    bridge.stats.borrow_mut().created += count;
    count
}

/// [`fill_copy`] from a shared `&Node` (avoids cloning `node.props` and empty attributes/tags per client of a session)
fn fill_copy_ref(state: &mut State, copy: InstanceId, node: &Node, (refs, attribute_refs): (&mut Vec<(InstanceId, NameId, InstanceId)>, &mut Vec<(InstanceId, Str, InstanceId)>)) {
    if let Some(mesh) = &node.mesh { crate::meshes_collision::receive(state, copy, mesh.clone()); }
    let mut props: Vec<(NameId, Value)> = Vec::with_capacity(node.props.len());
    for (name, value) in &node.props {
        match value.as_instance() {
            Some(instance) => refs.push((copy, *name, instance)),
            None => props.push((*name, value.clone())),
        }
    }
    let target = state.dom.at_mut(copy);
    target.props = crate::dom::Props::from(props);
    if !node.attributes.is_empty() {
        for (name, value) in node.attributes.iter() {
            if let Value::Instance(instance) = value {
                attribute_refs.push((copy, name.clone(), *instance));
            }
        }
        target.set_attributes(node.attributes.clone().into());
    }
    if !node.tags.is_empty() {
        target.set_tags(node.tags.clone().into());
    }
    if node.json {
        target.flags |= flags::JSON_MODULE;
    }
    if let Some(source) = &node.source {
        target.cold_mut().script = Some(Box::new(source.clone()));
    }
    target.set_studio_node(node.studio);
    target.flags |= node.studio_flags;
}

/// A client copy takes a node's values (instance values noted in `refs`, set once every copy is made): its properties as one
/// vector in the server's name order, its attributes, tags, source and flags. Returns whether `K::Name` was stored.
fn fill_copy(state: &mut State, copy: InstanceId, node: &mut Node, (refs, attribute_refs): (&mut Vec<(InstanceId, NameId, InstanceId)>, &mut Vec<(InstanceId, Str, InstanceId)>)) -> bool {
    if let Some(mesh) = node.mesh.take() { crate::meshes_collision::receive(state, copy, mesh); }
    let mut props = std::mem::take(&mut node.props);
    let mut has_name = false;
    props.retain(|(name, value)| {
        if *name == K::Name as NameId {
            has_name = true;
        }
        match value.as_instance() {
            Some(instance) => {
                refs.push((copy, *name, instance));
                false
            }
            None => true,
        }
    });
    for (name, value) in node.attributes.iter() {
        if let Value::Instance(instance) = value {
            attribute_refs.push((copy, name.clone(), *instance));
        }
    }
    let target = state.dom.at_mut(copy);
    target.props = crate::dom::Props::from(props);
    if !node.attributes.is_empty() {
        target.set_attributes(std::mem::take(&mut node.attributes).into());
    }
    if !node.tags.is_empty() {
        target.set_tags(node.tags.clone().into());
    }
    if node.json {
        target.flags |= flags::JSON_MODULE;
    }
    if let Some(source) = &node.source {
        target.cold_mut().script = Some(Box::new(source.clone()));
    }
    target.set_studio_node(node.studio);
    target.flags |= node.studio_flags;
    has_name
}

/// `root` and its replicated descendants as the client makes them (marked sent), in GetDescendants' order, as an instance
/// entering the containers in a move takes them ([`enter_new`]): what the client already has a copy of below it is left out,
/// listed in `known` with its parent (it comes back after the tree), as is what a later move of the batch brings under it;
/// a root out of the containers again by the batch's end takes its whole subtree
fn tree_of(state: &mut State, reflection: &Reflection, filter: &Filter, root: InstanceId, whole: &mut FxHashSet<InstanceId>, pending: &Pending, known: &mut Vec<(InstanceId, InstanceId)>) -> Vec<Node> {
    let flagged = state.dom.at(root).flags & flags::REPLICATED != 0;
    let mut nodes: Vec<Node> = Vec::new();
    let mut stack: Vec<(InstanceId, Option<u32>)> = vec![(root, None)];
    while let Some((id, parent)) = stack.pop() {
        let instance = state.dom.at(id);
        if id != root && !goes_along(state, id, flagged, pending) {
            continue;
        }
        if id != root && instance.flags & flags::SENT != 0 {
            if let Some(index) = parent {
                known.push((id, nodes[index as usize].id));
            }
            continue;
        }
        let node = node_of(state, reflection, filter, id, parent);
        let index = nodes.len() as u32;
        nodes.push(node);
        stack.extend(instance.children.iter().rev().map(|&child| (child, Some(index))));
        let target = state.dom.at_mut(id);
        target.flags |= flags::SENT;
        target.flags &= !flags::STALE;
        whole.insert(id);
    }
    nodes
}

/// Makes the levels a lazy import left for later in the subtrees `made` (what an import made): they would be made without the
/// engine's hooks, so nothing would send them; a client's copy and a tree take them whole
pub(super) fn make_whole(server: &Engine, made: &[InstanceId]) {
    let mut state = server.state.borrow_mut();
    let mut stack: Vec<InstanceId> = made.to_vec();
    while let Some(node) = stack.pop() {
        if state.dom.get(node).is_none() {
            continue;
        }
        if state.dom.at(node).has(flags::LAZY_PENDING) {
            crate::project::materialize_lazy(&mut state, &server.reflection, node);
        }
        state.dom.at(node).children.copy_to(&mut stack);
    }
}

/// Marks the subtrees `made` (what an import made below an instance the client has a copy of, or will have) [`flags::SENT`],
/// and [`flags::STALE`] too when that instance is out of the containers: its client copy holds them
pub(super) fn mark_sent(state: &mut State, original: InstanceId, made: &[InstanceId]) {
    let stale = state.dom.at(original).flags & flags::STALE;
    let mut stack: Vec<InstanceId> = made.to_vec();
    while let Some(node) = stack.pop() {
        let Some(instance) = state.dom.get_mut(node) else { continue };
        instance.flags |= flags::SENT | stale;
        state.dom.at(node).children.copy_to(&mut stack);
    }
}

/// A bundle import on the server at `original`, which the client holds `copy` of (lazy.rs `bundle_imported`; `made`: the
/// children the import made there, `removed`: those it took out): the copy takes what the import made at once, as the join
/// copies, with no event. The bundles were the place's from the join on, made when first looked at, as a plain run makes
/// them; so the client gets the instances as they were made, whichever side looked first and in whichever frame (a server's
/// write after it reaches the client as any other). Only what the import made is copied: a child a script parented there
/// meanwhile arrives as the server's changes do. What the import made is made whole on the server first ([`make_whole`]) and
/// replicates from now on as the join's copy does. A copy that stood for the bundle's root (its placeholder) becomes that root
/// in place, as the server's did: its class, values and flags. The children the import took out (the Studio-only placeholders
/// a bundle's members replace) leave the copy first, with no event as the server's install takes them out, so both lists keep
/// one order. Returns how many instances the client made.
pub(super) fn copy_import(server: &Engine, client: &Engine, bridge: &Bridge, original: InstanceId, copy: InstanceId, made: &[InstanceId], removed: &[InstanceId]) -> u64 {
    let Some(filter) = bridge.filter.borrow().clone() else { return 0 };
    // the client's copies of what the import took out, out of the copy
    let gone: Vec<InstanceId> = {
        let client_state = client.state.borrow();
        let ids = bridge.ids.borrow();
        removed.iter().filter_map(|&child| ids.to_client.get(child)).filter(|&child| client_state.dom.get(child).is_some_and(|instance| instance.parent == Some(copy))).collect()
    };
    // (with no event, as the server's install takes them out: never in a script's view)
    if !gone.is_empty() {
        let mut state = client.state.borrow_mut();
        for child in gone {
            state.dom.detach(child);
        }
    }
    make_whole(server, made);
    let reflection = &client.reflection;
    let mut copied: Vec<(InstanceId, InstanceId)> = Vec::new();
    {
        let mut server_state = server.state.borrow_mut();
        let mut client_state = client.state.borrow_mut();
        let mut ids = bridge.ids.borrow_mut();
        let mut refs: Vec<(InstanceId, NameId, InstanceId)> = Vec::new();
        let mut attribute_refs: Vec<(InstanceId, Str, InstanceId)> = Vec::new();
        // a placeholder becomes the bundle's root in place: the class, values and flags the server's took
        let placeholder = client_state.dom.at(copy).has(flags::BUNDLE_ROOT);
        if placeholder {
            client_state.dom.set_class(reflection, copy, server_state.dom.at(original).class);
            copy_values(&server_state, &mut client_state, reflection, &filter, original, copy, true, (&mut refs, &mut attribute_refs), crate::services::note_tag);
            let (_, kept) = studio_of(server_state.dom.at(original));
            client_state.dom.at_mut(copy).flags &= !((flags::STUDIO_ONLY | flags::BUNDLE_ROOT) & !kept);
            client_state.dom.note_written(copy);
        }
        // what the import made the client lacks, each with what is below it, after the copy's own children, in the server's
        // order (each list in its order: a node's children are pushed last first)
        let lacks = |ids: &super::bridge::Ids, client_state: &State, node: InstanceId| ids.to_client.get(node).is_none_or(|copy| client_state.dom.get(copy).is_none());
        let mut stack: Vec<(InstanceId, InstanceId)> = Vec::new();
        stack.extend(made.iter().rev().filter(|&&root| server_state.dom.get(root).is_some_and(|instance| instance.parent == Some(original)) && lacks(&ids, &client_state, root)).map(|&root| (root, copy)));
        while let Some((node, parent)) = stack.pop() {
            let class = server_state.dom.at(node).class;
            let made_copy = core::create(&mut client_state, reflection, class);
            client_state.dom.attach(made_copy, parent);
            ids.pair(node, made_copy);
            copy_values(&server_state, &mut client_state, reflection, &filter, node, made_copy, true, (&mut refs, &mut attribute_refs), crate::services::note_tag);
            copied.push((node, made_copy));
            stack.extend(server_state.dom.at(node).children.iter().rev().map(|&child| (child, made_copy)));
        }
        mark_sent(&mut server_state, original, made);
        // instance values, every copy made: the client's copy, or nil for one it lacks
        for (holder, name, target) in refs {
            let value = ids.to_client.get(target).map_or(Value::Nil, Value::Instance);
            client_state.dom.at_mut(holder).store(name, value);
        }
        for (holder, name, target) in attribute_refs {
            set_attribute_ref(&mut client_state, holder, &name, ids.to_client.get(target));
        }
        // (made in place, as the import made the server's: their joints are indexed as theirs are)
        for &(_, made_copy) in &copied {
            crate::world::joints::made_in_place(&mut client_state, reflection, made_copy);
        }
        if placeholder {
            crate::world::joints::made_in_place(&mut client_state, reflection, copy);
        }
        // (what still waits at it: loose bundles a look inside imports)
        #[cfg(feature = "bundles")]
        mirror_waiting(&server_state, &mut client_state, &ids, std::iter::once(original));
    }
    // the own collision groups of the WorldModels among them
    for (index, snapshot) in crate::services::physics::sent_models(server, copied.iter().map(|&(node, _)| node)) {
        if let Some(&(_, made_copy)) = copied.get(index as usize) {
            crate::services::physics::apply_model_snapshot(client, made_copy, snapshot);
        }
    }
    // (made in place: the client's style pass takes what is below the copy whole)
    crate::styles::attached(&mut client.state.borrow_mut(), copy);
    let count = copied.len() as u64;
    bridge.stats.borrow_mut().created += count;
    count
}

/// A replication message at the client's receive point: through the engine's setters, so its events queue as for a
/// script's change (deferred: they run at the legacy step's flush)
pub fn apply(lua: &Lua, client: &Rc<Engine>, endpoint: &Rc<Endpoint>, message: Msg) -> LuaResult<()> {
    let bridge = &endpoint.bridge;
    // (the server's Studio-only instances are paired as they are met: lazy.rs)
    let map = |id: InstanceId| super::lazy::to_client(client, endpoint, id);
    let live = |id: InstanceId| -> Option<InstanceId> {
        let copy = map(id)?;
        let state = client.state.borrow();
        state.dom.get(copy).filter(|instance| instance.flags & flags::DESTROYED == 0).map(|_| copy)
    };
    let mapped = |value: Value| -> Value {
        match value {
            Value::Instance(target) => map(target).map_or(Value::Nil, Value::Instance),
            other => other,
        }
    };
    match message {
        Msg::Tree { parent, mut nodes, groups } => {
            let Some(parent) = live(parent) else { return Ok(()) };
            let reflection = &client.reflection;
            let mut made: Vec<InstanceId> = Vec::with_capacity(nodes.len());
            let mut refs: Vec<(InstanceId, NameId, InstanceId)> = Vec::new();
            let mut attribute_refs: Vec<(InstanceId, Str, InstanceId)> = Vec::new();
            {
                let mut state = client.state.borrow_mut();
                if nodes.len() > 4 {
                    state.dom.reserve(nodes.len());
                }
                let mut ids = bridge.ids.borrow_mut();
                let mut any_tags_or_waits = false;
                for node in nodes.iter_mut() {
                    let copy = core::create(&mut state, reflection, node.class);
                    // (the server's values in name order, as Clone gives a copy its vector; instance values once every copy is
                    // made)
                    let has_name = fill_copy(&mut state, copy, node, (&mut refs, &mut attribute_refs));
                    if has_name {
                        state.dom.refresh_name(reflection, copy);
                    }
                    if let Some(index) = node.parent {
                        state.dom.attach(copy, made[index as usize]);
                    }
                    ids.pair(node.id, copy);
                    if !node.tags.is_empty() || !node.waits.is_empty() {
                        any_tags_or_waits = true;
                    }
                    made.push(copy);
                }
                if any_tags_or_waits {
                    for (node, &copy) in nodes.iter().zip(&made) {
                        for tag in &node.tags {
                            crate::services::tag_added(&mut state, copy, tag);
                        }
                        // (a copy of an instance where bundles wait: the client's look has the server import them)
                        #[cfg(feature = "bundles")]
                        if !node.waits.is_empty() {
                            state.project.model_assets.set_remote(copy, Some(node.waits.clone()));
                        }
                    }
                }
            }
            // instance values, every copy made (one the client makes of the snapshot is paired now: nothing borrowed)
            for (copy, name, target) in refs {
                let value = map(target).map_or(Value::Nil, Value::Instance);
                client.state.borrow_mut().dom.at_mut(copy).store(name, value);
            }
            for (copy, name, target) in attribute_refs {
                let target = map(target);
                set_attribute_ref(&mut client.state.borrow_mut(), copy, &name, target);
            }
            // the own collision groups of the WorldModels in it, before it enters: its parts take their ids from them then
            for (index, snapshot) in groups {
                if let Some(&copy) = made.get(index as usize) {
                    crate::services::physics::apply_model_snapshot(client, copy, snapshot);
                }
            }
            // what the server imported at an instance of the tree after the tree was sealed: in the tree before it enters, as
            // the bundle was in place (lazy.rs bundle_imported)
            let deferred: Vec<(InstanceId, super::bridge::Deferred)> = {
                let mut deferred = bridge.deferred.borrow_mut();
                if deferred.is_empty() {
                    Vec::new()
                } else {
                    nodes.iter().zip(&made).filter_map(|(node, &copy)| deferred.remove(&node.id).map(|taken| (copy, taken))).collect()
                }
            };
            for (copy, taken) in deferred {
                take_deferred(client, bridge, copy, taken);
            }
            // the tree enters at once: its DescendantAdded, ChildAdded, the tagged instances' added signals
            if let Some(&root) = made.first() {
                let _ = crate::lua::instance::set_parent(client, root, Some(parent));
            }
        }
        Msg::Detach { id } => {
            let Some(copy) = live(id) else { return Ok(()) };
            let children: Vec<InstanceId> = {
                let state = client.state.borrow();
                let ids = bridge.ids.borrow();
                state.dom.children_of(copy).iter().copied().filter(|&child| ids.to_server.get(child).is_some()).collect()
            };
            for child in children {
                client.state.borrow_mut().dom.pin(child);
                let _ = crate::lua::instance::set_parent(client, child, None);
            }
        }
        Msg::Parent { id, parent } => {
            let Some(copy) = live(id) else { return Ok(()) };
            let parent = parent.and_then(live);
            // (a copy the server took out of the containers stays the server's instance: kept while it is out)
            {
                let mut state = client.state.borrow_mut();
                if parent.is_none() {
                    state.dom.pin(copy);
                } else if state.dom.is_pinned(copy) {
                    state.dom.unpin(copy);
                }
            }
            let _ = crate::lua::instance::set_parent(client, copy, parent);
        }
        Msg::Prop { id, name, value, quiet } => {
            let Some(copy) = live(id) else { return Ok(()) };
            let value = mapped(value);
            let hooks = client.hooks.borrow();
            let mut state = client.state.borrow_mut();
            if quiet {
                core::raw_set_unsignalled(&mut state, &client.reflection, &hooks, copy, name, value);
            } else if crate::services::players::is_character(&state, copy, name) {
                // (a client fires CharacterRemoving and CharacterAdded from the change; the old character's removal came as its
                // own change before it: services/players.rs)
                crate::services::players::set_character(&mut state, &client.reflection, &hooks, copy, value, false, crate::services::players::Spawn::No);
            } else {
                core::raw_set(&mut state, &client.reflection, &hooks, copy, name, value);
            }
        }
        Msg::Attr { id, name, value } => {
            let Some(copy) = live(id) else { return Ok(()) };
            let value = match value {
                Value::Instance(target) => attribute_ref(map(target)),
                other => other,
            };
            let mut state = client.state.borrow_mut();
            core::set_attribute(&mut state, &client.reflection, copy, name, value);
        }
        Msg::Attributes { id, attributes } => {
            let Some(copy) = live(id) else { return Ok(()) };
            let attributes: crate::dom::Attributes = attributes
                .into_iter()
                .map(|(name, value)| {
                    let value = match value {
                        Value::Instance(target) => attribute_ref(map(target)),
                        other => other,
                    };
                    (name, value)
                })
                .collect::<Vec<_>>()
                .into();
            let mut state = client.state.borrow_mut();
            if let Some(instance) = state.dom.get_mut(copy) {
                instance.set_attributes(attributes);
                // (a rule's or a sheet's tokens: its sheet restyles)
                crate::styles::attribute_changed(&mut state, copy);
            }
        }
        Msg::Tag { id, tag, added } => {
            let Some(copy) = live(id) else { return Ok(()) };
            let mut state = client.state.borrow_mut();
            if added {
                core::add_tag(&mut state, copy, tag);
            } else {
                core::remove_tag(&mut state, copy, &tag);
            }
        }
        Msg::Destroy { id } => {
            // (an import kept for a copy whose tree never arrived goes with it)
            {
                let mut deferred = bridge.deferred.borrow_mut();
                if !deferred.is_empty() {
                    deferred.remove(&id);
                }
            }
            let Some(copy) = live(id) else { return Ok(()) };
            if client.state.borrow().dom.is_pinned(copy) {
                client.state.borrow_mut().dom.unpin(copy);
            }
            let _ = crate::lua::instance::destroy(lua, client, copy);
        }
        Msg::CollisionGroups(snapshot) => {
            crate::services::physics::apply_snapshot(client, *snapshot);
        }
        Msg::Mesh { id, binding } => {
            if let Some(copy) = live(id) { crate::meshes_collision::receive(&mut client.state.borrow_mut(), copy, binding); }
        }
        Msg::WorldGroups { id, snapshot } => {
            let Some(copy) = live(id) else { return Ok(()) };
            crate::services::physics::apply_model_snapshot(client, copy, *snapshot);
        }
        Msg::Fire { id, name, values } => {
            let Some(copy) = live(id) else { return Ok(()) };
            let mut state = client.state.borrow_mut();
            // (a Sound's Played, Paused or Stopped says what its copy's next start or stop is, for a recording's sound log)
            crate::world::sound::replicated_event(client, &mut state, copy, name);
            crate::instance::fire_event(&mut state, copy, name, values);
        }
        Msg::Event { .. } | Msg::Invoke { .. } | Msg::Return { .. } | Msg::Track(_) | Msg::Tool { .. } => {}
    }
    Ok(())
}

/// Applies one property write with `state` and `hooks` already held
#[inline]
fn write_prop(state: &mut State, reflection: &Reflection, hooks: &crate::Hooks, copy: InstanceId, name: NameId, value: Value, quiet: bool) {
    if quiet {
        core::raw_set_unsignalled(state, reflection, hooks, copy, name, value);
    } else if crate::services::players::is_character(state, copy, name) {
        crate::services::players::set_character(state, reflection, hooks, copy, value, false, crate::services::players::Spawn::No);
    } else {
        core::raw_set(state, reflection, hooks, copy, name, value);
    }
}

/// Applies a contiguous run of simple single-node owned `Msg::Tree` messages while holding
/// `bridge.ids`, `client.hooks` and `client.state` once, with zero intermediate `Vec` allocations.
/// Breaks to the general `apply` path on any multi-node tree, reference property/attribute,
/// collision-group snapshot, deferred bundle import, Tool, WorldModel-nested BasePart, or lazy parent.
pub(super) fn apply_trees_owned_slice(client: &Rc<Engine>, endpoint: &Rc<Endpoint>, messages: &mut [Msg], mut i: usize) -> usize {
    let bridge = &endpoint.bridge;
    if !bridge.deferred.borrow().is_empty() {
        return i;
    }
    let reflection = &client.reflection;
    let workspace = client.world().workspace;
    let mut ids = bridge.ids.borrow_mut();
    let hooks = client.hooks.borrow();
    let mut state = client.state.borrow_mut();
    #[cfg(feature = "bundles")]
    if !state.project.model_assets.idle() {
        return i;
    }
    let tool_class = state.collection.tools.class;
    // Count contiguous single-node trees to reserve DOM slots once.
    let run = messages[i..]
        .iter()
        .take_while(|m| matches!(m, Msg::Tree { nodes, groups, .. } if nodes.len() == 1 && groups.is_empty()))
        .count();
    if run > 4 {
        state.dom.reserve(run);
    }
    while i < messages.len() {
        let Msg::Tree { parent, nodes, groups } = &mut messages[i] else { break };
        if nodes.len() != 1 || !groups.is_empty() {
            break;
        }
        let parent_id = *parent;
        let Some(parent_copy) = ids.to_client.get(parent_id) else { break };
        if state.dom.get(parent_copy).is_none_or(|inst| inst.flags & flags::DESTROYED != 0) {
            nodes.clear();
            i += 1;
            continue;
        }
        let n = &nodes[0];
        if n.parent.is_some()
            || !n.waits.is_empty()
            || Some(n.class) == tool_class
            || n.props.iter().any(|(_, v)| v.as_instance().is_some())
            || n.attributes.iter().any(|(_, v)| matches!(v, Value::Instance(_)))
        {
            break;
        }
        let is_part = reflection.class(n.class).flags & crate::reflection::class_flags::BASE_PART != 0;
        if is_part
            && ((state.dom.is_home(parent_copy) && parent_copy != workspace)
                || state.dom.home(parent_copy).is_some_and(|home| home != workspace))
        {
            // WorldModel-nested parts need `changed_levels` cost charging in lua::instance::set_parent.
            break;
        }
        let mut node = nodes.swap_remove(0);
        let copy = core::create(&mut state, reflection, node.class);
        if let Some(mesh) = node.mesh.take() {
            crate::meshes_collision::receive(&mut state, copy, mesh);
        }
        let has_name = node.props.iter().any(|(name, _)| *name == K::Name as NameId);
        {
            let target = state.dom.at_mut(copy);
            target.props = crate::dom::Props::from(std::mem::take(&mut node.props));
            if !node.attributes.is_empty() {
                target.set_attributes(std::mem::take(&mut node.attributes).into());
            }
            if !node.tags.is_empty() {
                target.set_tags(node.tags.clone().into());
            }
            if node.json {
                target.flags |= flags::JSON_MODULE;
            }
            if let Some(source) = node.source.take() {
                target.cold_mut().script = Some(Box::new(source));
            }
            target.set_studio_node(node.studio);
            target.flags |= node.studio_flags;
        }
        if has_name {
            state.dom.refresh_name(reflection, copy);
        }
        ids.pair(node.id, copy);
        for tag in &node.tags {
            crate::services::tag_added(&mut state, copy, tag);
        }
        let _ = core::set_parent(&mut state, reflection, &hooks, copy, Some(parent_copy));
        i += 1;
    }
    i
}

/// Applies a contiguous run of owned `Msg::Prop` messages from a slice while holding `bridge.ids`, `client.hooks` and `client.state` once
pub(super) fn apply_props_owned_slice(client: &Rc<Engine>, endpoint: &Rc<Endpoint>, messages: &mut [Msg], mut i: usize) -> usize {
    let bridge = &endpoint.bridge;
    let reflection = &client.reflection;
    let mut ids = bridge.ids.borrow();
    let mut hooks = client.hooks.borrow();
    let mut state = client.state.borrow_mut();
    while i < messages.len() {
        let Msg::Prop { id, name, value, quiet } = &mut messages[i] else { break };
        let (id, name, quiet) = (*id, *name, *quiet);
        let value = std::mem::replace(value, Value::Nil);
        i += 1;
        if let Some((found_copy, value)) = try_apply_prop_owned(reflection, &ids, &hooks, &mut state, id, name, value, quiet) {
            drop((state, hooks, ids));
            let copy = found_copy.or_else(|| super::lazy::to_client(client, endpoint, id));
            let value = match value {
                Value::Instance(target) => super::lazy::to_client(client, endpoint, target).map_or(Value::Nil, Value::Instance),
                other => other,
            };
            ids = bridge.ids.borrow();
            hooks = client.hooks.borrow();
            state = client.state.borrow_mut();
            if let Some(copy) = copy
                && state.dom.get(copy).is_some_and(|instance| instance.flags & flags::DESTROYED == 0)
            {
                write_prop(&mut state, reflection, &hooks, copy, name, value, quiet);
            }
        }
    }
    i
}

/// Applies a contiguous run of owned `Msg::Prop` messages for `bit` from a shared slice while holding `bridge.ids`, `client.hooks` and `client.state` once
pub(super) fn apply_props_shared_owned_slice(client: &Rc<Engine>, endpoint: &Rc<Endpoint>, list: &mut [(u64, Msg)], bit: u64, mut i: usize) -> usize {
    let bridge = &endpoint.bridge;
    let reflection = &client.reflection;
    let mut ids = bridge.ids.borrow();
    let mut hooks = client.hooks.borrow();
    let mut state = client.state.borrow_mut();
    while i < list.len() {
        if list[i].0 & bit == 0 {
            i += 1;
            continue;
        }
        let Msg::Prop { id, name, value, quiet } = &mut list[i].1 else { break };
        let (id, name, quiet) = (*id, *name, *quiet);
        let value = std::mem::replace(value, Value::Nil);
        i += 1;
        if let Some((found_copy, value)) = try_apply_prop_owned(reflection, &ids, &hooks, &mut state, id, name, value, quiet) {
            drop((state, hooks, ids));
            let copy = found_copy.or_else(|| super::lazy::to_client(client, endpoint, id));
            let value = match value {
                Value::Instance(target) => super::lazy::to_client(client, endpoint, target).map_or(Value::Nil, Value::Instance),
                other => other,
            };
            ids = bridge.ids.borrow();
            hooks = client.hooks.borrow();
            state = client.state.borrow_mut();
            if let Some(copy) = copy
                && state.dom.get(copy).is_some_and(|instance| instance.flags & flags::DESTROYED == 0)
            {
                write_prop(&mut state, reflection, &hooks, copy, name, value, quiet);
            }
        }
    }
    i
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn try_apply_prop_owned(
    reflection: &Reflection,
    ids: &super::bridge::Ids,
    hooks: &crate::Hooks,
    state: &mut State,
    id: InstanceId,
    name: NameId,
    value: Value,
    quiet: bool,
) -> Option<(Option<InstanceId>, Value)> {
    let Some(copy) = ids.to_client.get(id) else {
        return Some((None, value));
    };
    if state.dom.get(copy).is_none_or(|instance| instance.flags & flags::DESTROYED != 0) {
        return None;
    }
    let value = match value {
        Value::Instance(target) => match ids.to_client.get(target) {
            Some(mapped) => Value::Instance(mapped),
            None => return Some((Some(copy), Value::Instance(target))),
        },
        other => other,
    };
    write_prop(state, reflection, hooks, copy, name, value, quiet);
    None
}

/// Applies a contiguous run of shared `&Msg::Prop` messages for `bit` from a slice while holding `bridge.ids`, `client.hooks` and `client.state` once
pub(super) fn apply_props_shared_ref_slice(client: &Rc<Engine>, endpoint: &Rc<Endpoint>, list: &[(u64, Msg)], bit: u64, mut i: usize) -> usize {
    let bridge = &endpoint.bridge;
    let reflection = &client.reflection;
    let mut ids = bridge.ids.borrow();
    let mut hooks = client.hooks.borrow();
    let mut state = client.state.borrow_mut();
    while i < list.len() {
        let (mask, ref msg) = list[i];
        if mask & bit == 0 {
            i += 1;
            continue;
        }
        let &Msg::Prop { id, name, ref value, quiet } = msg else { break };
        i += 1;
        let copy = match ids.to_client.get(id) {
            Some(copy) => copy,
            None => {
                drop((state, hooks, ids));
                let found = super::lazy::to_client(client, endpoint, id);
                let value = match value {
                    Value::Instance(target) => super::lazy::to_client(client, endpoint, *target).map_or(Value::Nil, Value::Instance),
                    other => other.clone(),
                };
                ids = bridge.ids.borrow();
                hooks = client.hooks.borrow();
                state = client.state.borrow_mut();
                if let Some(copy) = found
                    && state.dom.get(copy).is_some_and(|instance| instance.flags & flags::DESTROYED == 0)
                {
                    write_prop(&mut state, reflection, &hooks, copy, name, value, quiet);
                }
                continue;
            }
        };
        if state.dom.get(copy).is_none_or(|instance| instance.flags & flags::DESTROYED != 0) {
            continue;
        }
        let value = match value {
            Value::Instance(target) => match ids.to_client.get(*target) {
                Some(mapped) => Value::Instance(mapped),
                None => {
                    drop((state, hooks, ids));
                    let mapped = super::lazy::to_client(client, endpoint, *target).map_or(Value::Nil, Value::Instance);
                    ids = bridge.ids.borrow();
                    hooks = client.hooks.borrow();
                    state = client.state.borrow_mut();
                    if state.dom.get(copy).is_none_or(|instance| instance.flags & flags::DESTROYED != 0) {
                        continue;
                    }
                    mapped
                }
            },
            other => other.clone(),
        };
        write_prop(&mut state, reflection, &hooks, copy, name, value, quiet);
    }
    i
}

/// [`apply`] from a shared `&Msg` (avoids cloning `Msg::Tree`, `Msg::Prop` and other messages for each client of a session)
pub(super) fn apply_ref(lua: &Lua, client: &Rc<Engine>, endpoint: &Rc<Endpoint>, message: &Msg) -> LuaResult<()> {
    let bridge = &endpoint.bridge;
    let map = |id: InstanceId| super::lazy::to_client(client, endpoint, id);
    let live = |id: InstanceId| -> Option<InstanceId> {
        let copy = map(id)?;
        let state = client.state.borrow();
        state.dom.get(copy).filter(|instance| instance.flags & flags::DESTROYED == 0).map(|_| copy)
    };
    match message {
        Msg::Tree { parent, nodes, groups } => {
            let Some(parent) = live(*parent) else { return Ok(()) };
            let reflection = &client.reflection;
            let mut made: Vec<InstanceId> = Vec::with_capacity(nodes.len());
            let mut refs: Vec<(InstanceId, NameId, InstanceId)> = Vec::new();
            let mut attribute_refs: Vec<(InstanceId, Str, InstanceId)> = Vec::new();
            {
                let mut state = client.state.borrow_mut();
                let mut ids = bridge.ids.borrow_mut();
                for node in nodes {
                    let copy = core::create(&mut state, reflection, node.class);
                    fill_copy_ref(&mut state, copy, node, (&mut refs, &mut attribute_refs));
                    state.dom.refresh_name(reflection, copy);
                    if let Some(index) = node.parent {
                        state.dom.attach(copy, made[index as usize]);
                    }
                    ids.pair(node.id, copy);
                    made.push(copy);
                }
                for (node, &copy) in nodes.iter().zip(&made) {
                    for tag in &node.tags {
                        crate::services::tag_added(&mut state, copy, tag);
                    }
                    #[cfg(feature = "bundles")]
                    if !node.waits.is_empty() {
                        state.project.model_assets.set_remote(copy, Some(node.waits.clone()));
                    }
                }
            }
            for (copy, name, target) in refs {
                let value = map(target).map_or(Value::Nil, Value::Instance);
                client.state.borrow_mut().dom.at_mut(copy).store(name, value);
            }
            for (copy, name, target) in attribute_refs {
                let target = map(target);
                set_attribute_ref(&mut client.state.borrow_mut(), copy, &name, target);
            }
            for (index, snapshot) in groups {
                if let Some(&copy) = made.get(*index as usize) {
                    crate::services::physics::apply_model_snapshot(client, copy, snapshot.clone());
                }
            }
            let deferred: Vec<(InstanceId, super::bridge::Deferred)> = {
                let mut deferred = bridge.deferred.borrow_mut();
                if deferred.is_empty() {
                    Vec::new()
                } else {
                    nodes.iter().zip(&made).filter_map(|(node, &copy)| deferred.remove(&node.id).map(|taken| (copy, taken))).collect()
                }
            };
            for (copy, taken) in deferred {
                take_deferred(client, bridge, copy, taken);
            }
            if let Some(&root) = made.first() {
                let _ = crate::lua::instance::set_parent(client, root, Some(parent));
            }
        }
        &Msg::Detach { id } => {
            let Some(copy) = live(id) else { return Ok(()) };
            let children: Vec<InstanceId> = {
                let state = client.state.borrow();
                let ids = bridge.ids.borrow();
                state.dom.children_of(copy).iter().copied().filter(|&child| ids.to_server.get(child).is_some()).collect()
            };
            for child in children {
                client.state.borrow_mut().dom.pin(child);
                let _ = crate::lua::instance::set_parent(client, child, None);
            }
        }
        &Msg::Parent { id, parent } => {
            let Some(copy) = live(id) else { return Ok(()) };
            let parent = parent.and_then(live);
            {
                let mut state = client.state.borrow_mut();
                if parent.is_none() {
                    state.dom.pin(copy);
                } else if state.dom.is_pinned(copy) {
                    state.dom.unpin(copy);
                }
            }
            let _ = crate::lua::instance::set_parent(client, copy, parent);
        }
        Msg::Prop { id, name, value, quiet } => {
            let Some(copy) = live(*id) else { return Ok(()) };
            let value = match value {
                Value::Instance(target) => map(*target).map_or(Value::Nil, Value::Instance),
                other => other.clone(),
            };
            let hooks = client.hooks.borrow();
            let mut state = client.state.borrow_mut();
            write_prop(&mut state, &client.reflection, &hooks, copy, *name, value, *quiet);
        }
        Msg::Attr { id, name, value } => {
            let Some(copy) = live(*id) else { return Ok(()) };
            let value = match value {
                Value::Instance(target) => attribute_ref(map(*target)),
                other => other.clone(),
            };
            let mut state = client.state.borrow_mut();
            core::set_attribute(&mut state, &client.reflection, copy, name.clone(), value);
        }
        Msg::Attributes { id, attributes } => {
            let Some(copy) = live(*id) else { return Ok(()) };
            let attributes: crate::dom::Attributes = attributes
                .iter()
                .map(|(name, value)| {
                    let value = match value {
                        Value::Instance(target) => attribute_ref(map(*target)),
                        other => other.clone(),
                    };
                    (name.clone(), value)
                })
                .collect::<Vec<_>>()
                .into();
            let mut state = client.state.borrow_mut();
            if let Some(instance) = state.dom.get_mut(copy) {
                instance.set_attributes(attributes);
                // (a rule's or a sheet's tokens: its sheet restyles)
                crate::styles::attribute_changed(&mut state, copy);
            }
        }
        Msg::Tag { id, tag, added } => {
            let Some(copy) = live(*id) else { return Ok(()) };
            let mut state = client.state.borrow_mut();
            if *added {
                core::add_tag(&mut state, copy, tag.clone());
            } else {
                core::remove_tag(&mut state, copy, tag);
            }
        }
        &Msg::Destroy { id } => {
            {
                let mut deferred = bridge.deferred.borrow_mut();
                if !deferred.is_empty() {
                    deferred.remove(&id);
                }
            }
            let Some(copy) = live(id) else { return Ok(()) };
            if client.state.borrow().dom.is_pinned(copy) {
                client.state.borrow_mut().dom.unpin(copy);
            }
            let _ = crate::lua::instance::destroy(lua, client, copy);
        }
        Msg::CollisionGroups(snapshot) => {
            crate::services::physics::apply_snapshot(client, (**snapshot).clone());
        }
        Msg::Mesh { id, binding } => {
            if let Some(copy) = live(*id) { crate::meshes_collision::receive(&mut client.state.borrow_mut(), copy, binding.clone()); }
        }
        Msg::WorldGroups { id, snapshot } => {
            let Some(copy) = live(*id) else { return Ok(()) };
            crate::services::physics::apply_model_snapshot(client, copy, (**snapshot).clone());
        }
        Msg::Fire { id, name, values } => {
            let Some(copy) = live(*id) else { return Ok(()) };
            let mut state = client.state.borrow_mut();
            crate::world::sound::replicated_event(client, &mut state, copy, *name);
            crate::instance::fire_event(&mut state, copy, *name, values.clone());
        }
        Msg::Event { .. } | Msg::Invoke { .. } | Msg::Return { .. } | Msg::Track(_) | Msg::Tool { .. } => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Options, RunContext, loopback, mount::ProjectSpec};

    /// Replicating BaseParts directly under a WorldModel in ReplicatedStorage (or Workspace) must
    /// bail out of `apply_trees_owned_slice` to `lua::instance::set_parent` so `changed_levels`
    /// cost is charged on the client.
    #[test]
    fn basepart_replicated_directly_into_worldmodel_bails_to_set_parent() {
        let options = Options { mode: "play".into(), run_context: RunContext::Loopback, local_player: true, ..Options::default() };
        let client = loopback::start(&Engine::new, &options, &ProjectSpec::default(), loopback::Spec::default(), &|_, _| {}).unwrap();
        loopback::join(&client.lua, &client.engine).unwrap();
        let (server_lua, server_engine) = client.engine.peer_server().unwrap();
        let _ = &server_lua;

        let rs_server = crate::services::get_service(&server_engine, server_engine.world().game, "ReplicatedStorage").unwrap();
        let ws_server = server_engine.world().workspace;
        let world_model_class = server_engine.reflection.class_id("WorldModel").unwrap();
        let folder_class = server_engine.reflection.class_id("Folder").unwrap();
        let part_class = server_engine.reflection.class_id("Part").unwrap();

        let (wm_rs, wm_ws, folder_rs) = {
            let mut state = server_engine.state.borrow_mut();
            let wm_rs = core::create_named(&mut state, &server_engine.reflection, world_model_class, "RepWorld");
            let wm_ws = core::create_named(&mut state, &server_engine.reflection, world_model_class, "WsWorld");
            let folder_rs = core::create_named(&mut state, &server_engine.reflection, folder_class, "RepFolder");
            (wm_rs, wm_ws, folder_rs)
        };
        crate::lua::instance::set_parent(&server_engine, wm_rs, Some(rs_server)).unwrap();
        crate::lua::instance::set_parent(&server_engine, wm_ws, Some(ws_server)).unwrap();
        crate::lua::instance::set_parent(&server_engine, folder_rs, Some(rs_server)).unwrap();

        // Step until containers replicate to client.
        for _ in 0..4 {
            client.step(1.0 / 60.0).unwrap();
        }
        let endpoint = client.engine.loopback().unwrap();
        assert!(endpoint.bridge.ids.borrow().to_client.get(wm_rs).is_some(), "WorldModel under ReplicatedStorage replicated");
        assert!(endpoint.bridge.ids.borrow().to_client.get(wm_ws).is_some(), "WorldModel under Workspace replicated");
        assert!(endpoint.bridge.ids.borrow().to_client.get(folder_rs).is_some(), "Folder under ReplicatedStorage replicated");

        let make_part_tree = |parent: InstanceId, id: InstanceId| Msg::Tree {
            parent,
            nodes: vec![Node {
                id,
                class: part_class,
                parent: None,
                props: Vec::new(),
                attributes: Vec::new(),
                tags: Vec::new(),
                json: false,
                source: None,
                mesh: None,
                studio: crate::dom::StudioNode::None,
                studio_flags: 0,
                waits: Vec::new(),
            }],
            groups: Box::default(),
        };

        // Direct unit check on `apply_trees_owned_slice`: must bail (return 0) for parts directly under WorldModel.
        let mut msg_rs = [make_part_tree(wm_rs, InstanceId { index: 999_001, generation: 1 })];
        assert_eq!(apply_trees_owned_slice(&client.engine, &endpoint, &mut msg_rs, 0), 0, "Part directly under ReplicatedStorage.WorldModel must bail");
        let mut msg_ws = [make_part_tree(wm_ws, InstanceId { index: 999_002, generation: 1 })];
        assert_eq!(apply_trees_owned_slice(&client.engine, &endpoint, &mut msg_ws, 0), 0, "Part directly under Workspace.WorldModel must bail");

        // End-to-end loopback check: replicating parts directly into ReplicatedStorage.WorldModel charges changed_levels on client.
        let work_before_folder = client.engine.state.borrow().sched.work_total();
        for idx in 0..10 {
            let part = {
                let mut state = server_engine.state.borrow_mut();
                core::create_named(&mut state, &server_engine.reflection, part_class, &format!("FolderPart{idx}"))
            };
            crate::lua::instance::set_parent(&server_engine, part, Some(folder_rs)).unwrap();
        }
        for _ in 0..3 {
            client.step(1.0 / 60.0).unwrap();
        }
        let folder_work = client.engine.state.borrow().sched.work_total() - work_before_folder;

        let work_before_wm = client.engine.state.borrow().sched.work_total();
        for idx in 0..10 {
            let part = {
                let mut state = server_engine.state.borrow_mut();
                core::create_named(&mut state, &server_engine.reflection, part_class, &format!("WmPart{idx}"))
            };
            crate::lua::instance::set_parent(&server_engine, part, Some(wm_rs)).unwrap();
        }
        for _ in 0..3 {
            client.step(1.0 / 60.0).unwrap();
        }
        let wm_work = client.engine.state.borrow().sched.work_total() - work_before_wm;

        let wm_rs_client = endpoint.bridge.ids.borrow().to_client.get(wm_rs).unwrap();
        assert_eq!(client.engine.state.borrow().dom.children_of(wm_rs_client).len(), 10, "all 10 parts replicated into WorldModel");
        assert!(wm_work > folder_work, "WorldModel-parented parts must charge changed_levels cost (wm={wm_work}, folder={folder_work})");
    }
}

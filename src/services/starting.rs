//! What a session holds before a script makes anything: the services a playing client and a server list, and the instances the engine
//! or the place puts in them (measured: the whole tree of a place holding two parts, roblox-sim 0.747 and 0.748, a playing client and
//! its server, alike line for line in both and in every session, and a Studio 0.748 playtest's client and server and its edit mode,
//! two sessions; tools/parity/probes/starting_tree.luau, loopback/starting_tree.luau):
//!
//! - **The DataModel** (a play run) lists [`CLIENT_SERVICES`] or [`SERVER_SERVICES`], in that order, then what GetService made since.
//! - **Workspace** holds its Terrain (after the Camera), **GuiService** a ScreenshotHud, a client's **NetworkClient** its
//!   ClientReplicator (GetPlayer the local player), a client's **Player** its PlayerScripts, PlayerGui, StarterGear and Backpack in
//!   that order.
//! - **StarterPlayer** holds its StarterPlayerScripts and StarterCharacterScripts and **TextChatService** its four configurations:
//!   the place's own, which Studio makes in every place it opens (a Studio edit session of a place file without any has them, and so
//!   do its playtest's server and client; a sim session of that file has none). A server lists them in this order in every session; a
//!   client in an order of the session's.
//! - A server's **NetworkServer** holds a ServerReplicator for each player in the game, added before the player's PlayerAdded (a
//!   loopback client's a resumption before its player comes into Players: [`open`]) and taken out after its leave's events (the same
//!   network step for a closed connection, the next one's for a script's removal); its GetPlayer is the player from when it came into
//!   Players, after the leave too.
//! - **Stats** holds the StatsItems of stats_items.txt (a game script lists, renames, moves and destroys them; their values lack the
//!   capability Plugin), a connection's under Network: a client's one, a server's one a player. Left out: the 278 items
//!   under Memory.CoreMemory (names the engine's own allocations), those of a connection's Stats (its transport's), and what
//!   only a rendering client (FrameRateManager, Render) or Studio (ChangeHistory) has.
//! - **Loaded.** A server's game is never loaded: `game:IsLoaded()` is false at its first script, at its first resumptions and
//!   frames, after a player's join and spawn and 600 frames on, and its `Loaded` never fires. A client's is loaded from before
//!   any script but ReplicatedFirst's runs: those start before (IsLoaded false), and the load comes right after their starts,
//!   before their first resumption; at it the other scripts' starts are queued, then `Loaded` fires ([`begin_load`],
//!   [`finish_load`]; a harness's code runs after it). Edit mode's is loaded. (Measured: roblox-sim 0.747, a place `rojo build`
//!   made whose scripts log IsLoaded, Loaded, their starts, first resumptions and each RunService signal's first frame, a client
//!   in a process of its own; Deferred, Immediate and Default, two sessions each, alike but for one Deferred session whose load
//!   came a frame later. The services listed at the first script of each side are the ones above.)
//!
//! Each is made the first time something looks for the children of what holds it (lua/instance.rs `materialize`), silently (no event
//! fires for what was there from the start), and takes no serial of the run's ([`crate::dom::Dom::create_starting`]), so a run that
//! never looks makes none and numbers its instances as one that does. What a project or a place's hierarchy snapshot holds already
//! is kept: only a missing one is made.

use std::rc::Rc;

use mlua::prelude::*;

use super::{Behaviors, SetterFn, method};
use crate::{
    Engine, Hooks, InstanceId, K, NameId, Reflection, State,
    dom::flags,
    instance as core,
    lua::{convert, instance_value, values},
    scheduler::Muted,
    value::{Str, Value},
};

/// The services a playing client's DataModel lists once a game's scripts run, in order (FindService finds them without a
/// GetService first): GetService of any other makes it and fires the DataModel's ServiceAdded (measured, 0.747, a playing client
/// and a server: every service class looked up with FindService, tools/parity/probes/service_names.luau's sweep; ServiceAdded for
/// PathfindingService and HapticService, none for ProximityPromptService, Debris, TweenService, PhysicsService and TextService,
/// events_fired.luau).
const CLIENT_SERVICES: &[&str] = &[
    "Workspace", "RunService", "GuiService", "Stats", "TimerService", "SoundService", "VideoCaptureService", "LogService",
    "MicroProfilerService", "ContentProvider", "KeyframeSequenceProvider", "AnimationClipProvider", "Chat", "MarketplaceService",
    "Players", "PointsService", "NotificationService", "ReplicatedFirst", "HttpRbxApiService", "TweenService", "MaterialService",
    "TextChatService", "TextService", "PermissionsService", "SharedTableRegistry", "StarterPlayer", "StarterPack", "StarterGui",
    "LocalizationService", "PolicyService", "TeleportService", "JointsService", "CollectionService", "PhysicsService", "BadgeService",
    "FriendService", "InsertService", "GamePassService", "Debris", "CookiesService", "Selection", "UserInputService",
    "KeyboardService", "MouseService", "VRService", "ContextActionService", "ScriptService", "AssetService", "TouchInputService",
    "BrowserService", "CaptureService", "AnalyticsService", "SlimContentProvider", "Packages", "GuidRegistryService", "ScriptContext",
    "ServerScriptService", "DataStoreService", "MemoryStoreService", "MessagingService", "HttpService", "NetworkClient",
    "ReplicatedStorage", "Lighting", "Teams", "FeatureRestrictionManager", "CommerceService", "RecommendationService", "TestService",
    "AdService", "SocialService", "ProximityPromptService", "VoiceChatService", "AvatarCreationService", "AvatarEditorService",
    "GenerationService", "ScriptProfilerService", "HeapProfilerService", "ModerationService", "VideoService",
];

/// [`CLIENT_SERVICES`] on a server. (ServerStorage is where Studio's server lists it; a place without one lists it last.)
const SERVER_SERVICES: &[&str] = &[
    "Workspace", "RunService", "GuiService", "Stats", "TimerService", "SoundService", "VideoCaptureService", "LogService",
    "MicroProfilerService", "ContentProvider", "KeyframeSequenceProvider", "AnimationClipProvider", "Chat", "Players",
    "ScriptContext", "MarketplaceService", "PointsService", "NotificationService", "ReplicatedFirst", "HttpRbxApiService",
    "TweenService", "MaterialService", "TextChatService", "TextService", "PermissionsService", "SharedTableRegistry", "StarterPlayer",
    "StarterPack", "StarterGui", "LocalizationService", "PolicyService", "TeleportService", "JointsService", "CollectionService",
    "PhysicsService", "BadgeService", "FriendService", "InsertService", "GamePassService", "Debris", "CookiesService", "Selection",
    "UserInputService", "KeyboardService", "MouseService", "VRService", "ContextActionService", "ScriptService", "AssetService",
    "TouchInputService", "BrowserService", "CaptureService", "AnalyticsService", "SlimContentProvider", "Packages",
    "GuidRegistryService", "Lighting", "ServerScriptService", "ServerStorage", "DataStoreService", "MemoryStoreService",
    "MessagingService", "HttpService", "NetworkServer", "ClusterPacketCache", "Teams", "FeatureRestrictionManager",
    "CommerceService", "RecommendationService", "ReplicatedStorage", "TestService", "AdService", "SocialService",
    "ProximityPromptService", "VoiceChatService", "AvatarCreationService", "AvatarEditorService", "GenerationService",
    "ScriptProfilerService", "HeapProfilerService", "ModerationService", "VideoService",
];

/// What else holds children from the start, by class: their classes, in order. (A NetworkServer's and the Stats' are the
/// connections', the Workspace's its Terrain after its Camera: [`make`].)
const CHILDREN: &[(&str, &[&str])] = &[
    ("GuiService", &["ScreenshotHud"]),
    ("NetworkClient", &["ClientReplicator"]),
    ("Player", &["PlayerScripts", "PlayerGui", "StarterGear", "Backpack"]),
    ("StarterPlayer", &["StarterPlayerScripts", "StarterCharacterScripts"]),
    ("TextChatService", &["ChatWindowConfiguration", "ChatInputBarConfiguration", "BubbleChatConfiguration", "ChannelTabsConfiguration"]),
];

/// The services whose starting children a loopback run's server sends its client, as the rest of what they hold
const SHARED: &[&str] = &["Workspace", "StarterPlayer", "TextChatService"];

/// The Stats' items: a line each, indented below its parent, its class's letter first ([`item_class`]); `*256` at a name's end
/// stands for 256 of them, numbered from 0. Sections: what every session has, what a connection has on either side, and what only a
/// client's or a server's has.
const STATS_ITEMS: &str = include_str!("stats_items.txt");

/// A player's connection to a server: the player, its ServerReplicator and its items under the Stats' Network, once each was made,
/// and whether the player came into Players yet (a loopback client's connection opens a resumption before: [`open`]).
#[derive(Debug)]
struct Connection {
    player: InstanceId,
    replicator: Option<InstanceId>,
    stats: Option<InstanceId>,
    joined: bool,
}

/// An engine's starting instances that are not made yet, and a server's connections.
#[derive(Default, Debug)]
pub struct Starting {
    play: bool,
    server: bool,
    /// What holds starting children that are not made yet
    waiting: Vec<InstanceId>,
    /// The highest slot in `waiting`: a look at the children of anything above it is one compare
    highest: u32,
    connections: Vec<Connection>,
    /// The players that left since the last network step: their connections end at it ([`end_connections`])
    left: Vec<InstanceId>,
    /// Every ServerReplicator's player, from when it came into Players (GetPlayer answers it after the leave too)
    players: Vec<(InstanceId, InstanceId)>,
    /// A client's boot before its load: its ReplicatedFirst scripts' starts ([`begin_load`])
    loading: bool,
}

impl Starting {
    /// An engine's as it starts: a play run's or edit mode's, a server's or a client's
    pub fn begin(&mut self, play: bool, server: bool) {
        (self.play, self.server) = (play, server);
    }

    /// Whether `id` holds starting children that are not made yet ([`make`])
    #[inline]
    pub fn waits(&self, id: InstanceId) -> bool {
        id.index <= self.highest && self.waiting.contains(&id)
    }

    /// Whether `root` or any descendant of `root` holds starting children that are not made yet
    #[inline]
    pub fn any_under(&self, dom: &crate::dom::Dom, root: InstanceId) -> bool {
        if self.waiting.is_empty() {
            return false;
        }
        self.waiting.iter().any(|&id| id == root || dom.is_descendant_of(id, root))
    }

    /// `id`, of class `class`, was made by the engine: its starting children are made when something looks for them
    pub fn note(&mut self, id: InstanceId, class: &str) {
        let holds = match class {
            "Workspace" | "GuiService" | "StarterPlayer" | "TextChatService" => true,
            "DataModel" | "Stats" => self.play,
            "NetworkClient" | "Player" => self.play && !self.server,
            "NetworkServer" => self.play && self.server,
            _ => false,
        };
        if holds {
            self.waiting.push(id);
            self.highest = self.highest.max(id.index);
        }
    }

    fn take(&mut self, id: InstanceId) -> bool {
        match self.waiting.iter().position(|&waiting| waiting == id) {
            Some(at) => {
                self.waiting.swap_remove(at);
                true
            }
            None => false,
        }
    }
}

/// DataModel:IsLoaded: false on a playing server, and on a client during its boot's ReplicatedFirst starts
#[inline]
pub fn loaded(state: &State) -> bool {
    let starting = &state.starting;
    !(starting.loading || (starting.play && starting.server))
}

/// A playing client's boot (loopback/mod.rs `boot`): its game is not loaded until [`finish_load`]
pub fn begin_load(state: &mut State) {
    if state.starting.play && !state.starting.server {
        state.starting.loading = true;
    }
}

/// A playing client's boot: its game is loaded now. The DataModel's Loaded fires, its handlers queued after what is queued already
/// (the boot's queued starts).
pub fn finish_load(engine: &Engine) {
    let game = engine.world().game;
    let mut state = engine.state.borrow_mut();
    if !std::mem::take(&mut state.starting.loading) {
        return;
    }
    if let Some(name) = engine.reflection.name_id("Loaded") {
        core::fire_event(&mut state, game, name, Vec::new());
    }
}

/// Whether the DataModel's GetService of `name` makes nothing new (no ServiceAdded): a service either side's client holds from the
/// start, and on a server its own. A server's SpawnerService is made by the first character's spawn (a game script gets it from then
/// on; ree's spawns do not make it).
pub fn holds_service(name: &str, server: bool) -> bool {
    CLIENT_SERVICES.contains(&name) || (server && (name == "SpawnerService" || SERVER_SERVICES.contains(&name)))
}

/// Whether the DataModel of a play run's client (a server's with `server`) holds `name` from the start
pub fn side_holds_service(name: &str, server: bool) -> bool {
    if server { SERVER_SERVICES.contains(&name) } else { CLIENT_SERVICES.contains(&name) }
}

fn create(state: &mut State, reflection: &Reflection, class_name: &str, name: &str) -> Option<InstanceId> {
    let class = reflection.class_id(class_name)?;
    let id = core::create_starting(state, reflection, class);
    if state.dom.at(id).name.as_bytes() != name.as_bytes() {
        core::raw_set_silent(state, reflection, id, K::Name as NameId, Value::String(Str::from(name)));
    }
    Some(id)
}

fn child_of_class(state: &State, reflection: &Reflection, parent: InstanceId, class: &str) -> Option<InstanceId> {
    state.dom.find_child_of_class(parent, reflection.class_id(class)?)
}

/// Makes the starting children of `id` that are missing. Call it with the state unborrowed, for an instance that
/// [`Starting::waits`].
pub fn make(engine: &Engine, id: InstanceId) {
    let reflection = &engine.reflection;
    let mut state = engine.state.borrow_mut();
    let state = &mut *state;
    if !state.starting.take(id) {
        return;
    }
    match &*reflection.class(state.dom.at(id).class).name {
        "DataModel" => {
            let names = if state.starting.server { SERVER_SERVICES } else { CLIENT_SERVICES };
            let services: Vec<InstanceId> = names.iter().filter_map(|name| service(state, reflection, id, name)).collect();
            state.dom.lead_children(id, &services);
        }
        "Workspace" => {
            make_terrain(state, reflection, engine.world().camera, id);
        }
        "Stats" => {
            let mut items = Items::of("[session]");
            items.make(state, reflection, id);
            if state.starting.server {
                for at in 0..state.starting.connections.len() {
                    state.starting.connections[at].stats = connection_items(state, reflection, id);
                }
            } else {
                connection_items(state, reflection, id);
            }
        }
        "NetworkServer" => {
            for at in 0..state.starting.connections.len() {
                if let Some(replicator) = make_replicator(state, reflection, at) {
                    state.dom.attach(replicator, id);
                }
            }
        }
        class => {
            let Some((_, classes)) = CHILDREN.iter().find(|(holder, _)| *holder == class) else { return };
            let mut children = Vec::with_capacity(classes.len());
            for class in *classes {
                // (one a project made of another class under its name stands for it)
                let child = child_of_class(state, reflection, id, class).or_else(|| state.dom.find_child(id, class.as_bytes())).or_else(|| {
                    let made = create(state, reflection, class, class)?;
                    state.dom.attach(made, id);
                    Some(made)
                });
                children.extend(child);
            }
            state.dom.lead_children(id, &children);
        }
    }
}

/// The DataModel's service `name`, made when it is missing, as GetService makes it but outside the run's numbering and without the
/// DataModel's ServiceAdded
fn service(state: &mut State, reflection: &Reflection, game: InstanceId, name: &str) -> Option<InstanceId> {
    if let Some(found) = child_of_class(state, reflection, game, name) {
        return Some(found);
    }
    let made = create(state, reflection, name, super::service_instance_name(name))?;
    super::place_service(state, reflection, game, made, name);
    Some(made)
}

/// The Workspace's Terrain (Studio's Workspace always holds one; scripts adorn and parent to it, and it draws nothing and holds no
/// voxels here), made when it is missing.
pub fn terrain(engine: &Engine, workspace: InstanceId) -> Option<InstanceId> {
    make_terrain(&mut engine.state.borrow_mut(), &engine.reflection, engine.world().camera, workspace)
}

fn make_terrain(state: &mut State, reflection: &Reflection, camera: InstanceId, workspace: InstanceId) -> Option<InstanceId> {
    if let Some(found) = child_of_class(state, reflection, workspace, "Terrain") {
        return Some(found);
    }
    let made = create(state, reflection, "Terrain", "Terrain")?;
    state.dom.attach(made, workspace);
    state.dom.at_mut(made).set_flag(flags::PARENT_LOCKED, true);
    if state.dom.parent_of(camera) == Some(workspace) && state.dom.children_of(workspace).first() == Some(&camera) {
        state.dom.lead_children(workspace, &[camera, made]);
    } else {
        state.dom.lead_children(workspace, &[made]);
    }
    Some(made)
}

/// A loopback join, before the server's containers are copied: the server's starting children that its client has too are made, so
/// the copy pairs them, and the client makes none of its own. (Under a place's hierarchy snapshot each side makes the
/// snapshot's, paired as those are: loopback/lazy.rs.)
pub fn share(server: &Engine, client: &Engine) {
    if server.state.borrow().project.has_studio() {
        return;
    }
    for name in SHARED {
        let Some(original) = service(&mut server.state.borrow_mut(), &server.reflection, server.world().game, name) else { continue };
        make(server, original);
        let mut state = client.state.borrow_mut();
        if let Some(copy) = service(&mut state, &client.reflection, client.world().game, name) {
            state.starting.take(copy);
        }
    }
}

/// A player coming into a server's Players, before its own events: its connection, opened now unless it was ([`open`]), and from
/// now on its ServerReplicator's GetPlayer answers it.
pub(super) fn connect(state: &mut State, reflection: &Reflection, hooks: &Hooks, game: InstanceId, player: InstanceId) {
    if !state.starting.play {
        return;
    }
    let at = match state.starting.connections.iter().position(|connection| connection.player == player) {
        Some(at) if state.starting.connections[at].joined => return,
        Some(at) => at,
        None => {
            open_connection(state, reflection, hooks, game, player);
            state.starting.connections.len() - 1
        }
    };
    let connection = &mut state.starting.connections[at];
    connection.joined = true;
    if let Some(replicator) = connection.replicator {
        state.starting.players.push((replicator, player));
    }
}

/// A loopback client's connection to the server opening, before its player comes into Players (loopback/mod.rs join): its
/// ServerReplicator and its Stats items, where what holds them was looked into (else they are made with the rest of it). Returns
/// whether a ServerReplicator went into the NetworkServer, whose ChildAdded then fires a resumption before the player's
/// PlayerAdded, when its GetPlayer is nil and Players does not hold the player yet (measured, a 0.747 server, two sessions of two
/// clients: tools/parity/probes/loopback/starting_replicators.luau).
pub fn open(engine: &Engine, player: InstanceId) -> bool {
    let hooks = engine.hooks.borrow();
    let mut state = engine.state.borrow_mut();
    let state = &mut *state;
    if !state.starting.play || state.starting.connections.iter().any(|connection| connection.player == player) {
        return false;
    }
    open_connection(state, &engine.reflection, &hooks, engine.world().game, player)
}

/// [`open`]'s connection (and [`connect`]'s, for a player that comes in without one: a harness's Context.Join)
fn open_connection(state: &mut State, reflection: &Reflection, hooks: &Hooks, game: InstanceId, player: InstanceId) -> bool {
    state.starting.left.retain(|&left| left != player);
    state.starting.connections.push(Connection { player, replicator: None, stats: None, joined: false });
    let at = state.starting.connections.len() - 1;
    let mut parented = false;
    if let Some(server) = child_of_class(state, reflection, game, "NetworkServer").filter(|&server| !state.starting.waits(server))
        && let Some(replicator) = make_replicator(state, reflection, at)
    {
        let muted = Muted::raise(&state.sched.muted);
        parented = core::set_parent_unlocked(state, reflection, hooks, replicator, Some(server)).is_ok();
        drop(muted);
    }
    if let Some(stats) = child_of_class(state, reflection, game, "Stats").filter(|&stats| !state.starting.waits(stats)) {
        state.starting.connections[at].stats = connection_items(state, reflection, stats);
    }
    parented
}

/// A player left a server's Players: its connection ends at the next network step ([`end_connections`]).
pub(super) fn left(state: &mut State, player: InstanceId) {
    if state.starting.connections.iter().any(|connection| connection.player == player) {
        state.starting.left.push(player);
    }
}

/// A server's network step, after its leaves: the connections of the players that left end (their ServerReplicators and Stats items go).
pub(super) fn end_connections(state: &mut State, reflection: &Reflection, hooks: &Hooks) {
    if state.starting.left.is_empty() {
        return;
    }
    for player in std::mem::take(&mut state.starting.left) {
        let Some(at) = state.starting.connections.iter().position(|connection| connection.player == player) else { continue };
        let connection = state.starting.connections.remove(at);
        let muted = Muted::raise(&state.sched.muted);
        for id in [connection.replicator, connection.stats].into_iter().flatten() {
            if state.dom.get(id).is_some() {
                let _ = core::set_parent_unlocked(state, reflection, hooks, id, None);
            }
        }
        drop(muted);
    }
}

fn make_replicator(state: &mut State, reflection: &Reflection, at: usize) -> Option<InstanceId> {
    let replicator = create(state, reflection, "ServerReplicator", "ServerReplicator")?;
    // (refuses every Parent write once the server has it, its connection's end included)
    state.dom.at_mut(replicator).set_flag(flags::PARENT_LOCKED, true);
    let connection = &mut state.starting.connections[at];
    connection.replicator = Some(replicator);
    if connection.joined {
        let player = connection.player;
        state.starting.players.push((replicator, player));
    }
    Some(replicator)
}

/// NetworkReplicator:GetPlayer: a client's own player, a server's replicator's
pub(super) fn replicator_player(engine: &Engine, replicator: InstanceId) -> Option<InstanceId> {
    let state = engine.state.borrow();
    match state.starting.players.iter().find(|&&(id, _)| id == replicator) {
        Some(&(_, player)) => state.dom.get(player).is_some().then_some(player),
        None => engine.world().local_player,
    }
}

/// A connection's items, under the Stats' Network: the item that holds them
fn connection_items(state: &mut State, reflection: &Reflection, stats: InstanceId) -> Option<InstanceId> {
    let network = state.dom.find_child(stats, b"Network")?;
    let holder = create(state, reflection, "StatsItem", "ServerStatsItem")?;
    for section in ["[connection]", if state.starting.server { "[server]" } else { "[client]" }] {
        Items::of(section).make(state, reflection, holder);
    }
    state.dom.attach(holder, network);
    Some(holder)
}

/// What a write to the Terrain leaves as it was, once its value is cast: no Changed, no error (measured, roblox-sim 0.747, a client and a
/// server: every property of it a game script may write, tools/parity/probes/starting_terrain.luau). Its Rotation is here with its
/// Orientation, its Velocity with RotVelocity (AssemblyLinearVelocity and AssemblyAngularVelocity are kept).
const TERRAIN_KEEPS: &[&str] = &[
    "Anchored", "Archivable", "CFrame", "CanCollide", "Elasticity", "Friction", "Locked", "Material", "Name", "Orientation", "Position",
    "Reflectance", "RotVelocity", "Rotation", "Size", "Transparency", "Velocity",
];

/// Installs what the instances a session starts with answer of their own: a NetworkReplicator's GetPlayer and the writes the Terrain
/// keeps nothing of.
pub(super) fn install(behaviors: &mut Behaviors, reflection: &Reflection) {
    if let (Some(replicator), Some(get_player)) = (reflection.class_id("NetworkReplicator"), reflection.name_id("GetPlayer")) {
        behaviors.add_method(replicator, get_player, method(|lua, engine, id, _| {
            Ok(values([match replicator_player(engine, id) {
                Some(player) => instance_value(lua, engine, player)?,
                None => LuaValue::Nil,
            }]))
        }));
    }
    let Some(terrain) = reflection.class_id("Terrain") else { return };
    for name in TERRAIN_KEEPS {
        let Some(name) = reflection.name_id(name) else { continue };
        let Some(property) = reflection.class(terrain).properties.get(&name).copied() else { continue };
        let info = reflection.property(property).clone();
        let keeps: SetterFn = Rc::new(move |lua, engine, _, value| {
            convert::coerce(lua, engine, &info, &value)?;
            Ok(())
        });
        behaviors.add_setter(terrain, name, keeps);
    }
    // (a BrickColor makes it the default colour again, whichever it is: measured likewise)
    if let (Some(name), Some(color)) = (reflection.name_id("BrickColor"), reflection.name_id("Color"))
        && let Some(info) = reflection.class(terrain).properties.get(&name).map(|&property| reflection.property(property).clone())
    {
        let resets: SetterFn = Rc::new(move |lua, engine, id, value| {
            convert::coerce(lua, engine, &info, &value)?;
            let default = engine.state.borrow().dom.defaults.get(engine.state.borrow().dom.at(id).class, color).cloned();
            if let Some(default) = default {
                crate::lua::instance::set_property(engine, id, color, default);
            }
            Ok(())
        });
        behaviors.add_setter(terrain, name, resets);
    }
}

fn item_class(letter: &str) -> &'static str {
    match letter {
        "i" => "RunningAverageItemInt",
        "d" => "RunningAverageItemDouble",
        "t" => "TotalCountTimeIntervalItem",
        _ => "StatsItem",
    }
}

/// One section of [`STATS_ITEMS`]
struct Items(&'static str);

impl Items {
    fn of(section: &str) -> Items {
        let start = STATS_ITEMS.find(section).map_or(STATS_ITEMS.len(), |at| at + section.len());
        let rest = &STATS_ITEMS[start..];
        Items(&rest[..rest.find('[').unwrap_or(rest.len())])
    }

    /// Makes the section's items below `root`
    fn make(&mut self, state: &mut State, reflection: &Reflection, root: InstanceId) {
        let mut parents = vec![root];
        for line in self.0.lines().filter(|line| !line.is_empty()) {
            let depth = line.bytes().take_while(|&byte| byte == b'\t').count();
            let Some((letter, name)) = line[depth..].split_once(' ') else { continue };
            parents.truncate(depth + 1);
            let parent = parents[depth];
            let (name, count) = match name.split_once('*') {
                Some((name, count)) => (name, count.parse::<u32>().ok()),
                None => (name, None),
            };
            for number in 0..count.unwrap_or(1) {
                let made = match count {
                    Some(_) => create(state, reflection, item_class(letter), &format!("{name}{number}")),
                    None => create(state, reflection, item_class(letter), name),
                };
                let Some(made) = made else { return };
                state.dom.attach(made, parent);
                if parents.len() == depth + 1 {
                    parents.push(made);
                } else {
                    parents[depth + 1] = made;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every section of stats_items.txt is there, its items one level below the last at most, with a class each.
    #[test]
    fn stats_items_parse() {
        for section in ["[session]", "[connection]", "[client]", "[server]"] {
            let mut depth_before = 0;
            let mut count = 0;
            for line in Items::of(section).0.lines().filter(|line| !line.is_empty()) {
                let depth = line.bytes().take_while(|&byte| byte == b'\t').count();
                assert!(depth <= depth_before + 1 && (count > 0 || depth == 0), "{section}: {line}");
                let (letter, name) = line[depth..].split_once(' ').expect("a letter and a name");
                assert!(["s", "i", "d", "t"].contains(&letter) && !name.is_empty(), "{section}: {line}");
                (depth_before, count) = (depth, count + 1);
            }
            assert!(count > 0, "{section}");
        }
    }
}

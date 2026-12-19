//! Asset manifest bundle mounts (rur.json `modelAssets`, `ree record --assets`): a project's manifest
//! ([`MANIFEST`]) names its bundles (`["Models/Props"] = { AssetId = 1, Version = 2 }`), each an
//! uploaded model asset a game installs at that path. Only the manifest's
//! folders are mounted at startup, with a placeholder where each bundle goes; a bundle imports when
//! a script finds, tests or touches its placeholder or looks inside it, before script code measures
//! or clones it. Imported as a game's asset installer installs it (an uploaded bundle in place, a
//! loose one's members beside it):
//! the placeholder becomes the bundle's one instance in place (its class, properties, attributes,
//! tags and children; its name stays the path's last segment, and a script holding it holds the
//! instance), and a `_Loose` bundle's members go into its parent folder. The bundles come from a
//! [`BundleSource`]: an asset worker process ([`AssetWorker`]) unless the host sets another
//! ([`Engine::set_bundle_source`]); a source whose files hold only the children of a bundle's
//! instance ([`BundleShape::Members`]) mounts each bundle's children in a folder, as before. A
//! manifest line `["<key>"] = { AliasOf = "<path>" }` is a copy of the Model at that path, made when
//! a script asks for the alias's path by name ([`requested`]).
//!
//! The bundles a run imported are remembered ([`remember`]; `recent-<mount>.txt` beside the bundle
//! files): the next mount of the same bundles decodes those of them its source already holds on
//! other threads ([`Decoding`]) while the project mounts and scripts start, and imports take them
//! from there. A thread that runs many engines keeps bundles converted between them
//! ([`keep_bundles`]).
use super::plan::Mapping;
use super::*;
use serde_json::json;
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    ffi::OsString,
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        mpsc::RecvTimeoutError,
    },
    time::Duration,
};
use crate::sort::channel::{Receiver, channel};

/// Where manifest bundles come from.
pub trait BundleSource {
    /// The manifest's bundle keys (`Visuals/...`, `Models/...`) of the project folder `project`.
    fn catalog(&mut self, project: &Path) -> Result<Vec<String>, String>;
    /// A model file holding bundle `key`, as [`BundleSource::shape`] says.
    fn bundle(&mut self, project: &Path, key: &str) -> Result<PathBuf, String>;
    /// Bundle `key`'s model file when the source holds it already (no download, no worker): what
    /// [`BundleSource::bundle`] would return. None when it would have to fetch it (the default).
    fn cached(&mut self, _av: &Path, _key: &str) -> Option<PathBuf> {
        None
    }
    /// What the source's bundle files hold: [`BundleShape::Members`] unless it says otherwise.
    fn shape(&self) -> BundleShape {
        BundleShape::Members
    }
    /// Where bundle `key`'s file is when the source holds it, whether it does now or not (a run that found it missing notes
    /// it: a prepared run is stale once it is there). None when the source cannot say (the default).
    fn expected(&mut self, _project: &Path, _key: &str) -> Option<PathBuf> {
        None
    }
    /// [`BundleSource::bundle`] of each of `keys`, in order: one after another unless the source fetches several at once.
    fn fetch_many(&mut self, project: &Path, keys: &[String]) -> Vec<Result<PathBuf, String>> {
        keys.iter().map(|key| self.bundle(project, key)).collect()
    }
}

/// How many asset workers fetch bundles at once for a CollectionService lookup's tags ([`BundleSource::fetch_many`])
const FETCHERS: usize = 4;

/// What a [`BundleSource`]'s bundle files hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BundleShape {
    /// The children of the bundle's one instance (an asset worker's `bundle` command, which
    /// roblox-ui-renderer's asset helper asks for): the instance's class and values are not in the
    /// file, so its path holds a Folder of them
    #[default]
    Members,
    /// The bundle as uploaded (the asset's own file): the instance the game installs at its path
    /// (`InsertService:LoadAssetVersion` wraps it; the installer takes the wrapper's one child)
    Uploaded,
}

/// The last segment of a loose bundle's key: its members go into the folder above
const LOOSE: &str = "_Loose";

/// Where a project folder keeps its asset manifest: a Luau module returning a table with one bundle a
/// line, `["<key>"] = { AssetId = <id>, Version = <version>, ... },`
pub const MANIFEST: &str = "asset-manifest.luau";

/// The warning of a bundle mount whose roots have no manifest
const NO_MANIFEST: &str = "modelAssets: no project folder above the roots holds the asset manifest";

fn is_loose(key: &str) -> bool {
    key.rsplit('/').next() == Some(LOOSE)
}

#[derive(Default)]
pub struct ModelAssets {
    source: Option<Box<dyn BundleSource>>,
    /// What the source's files hold
    shape: BundleShape,
    project: PathBuf,
    /// The bundles waiting at each placeholder (the bundle it stands for) or folder (loose ones)
    pending: FxHashMap<InstanceId, Vec<String>>,
    /// Bundles decoded ahead (the last run's imports)
    decoding: Option<Arc<Decoding>>,
    /// Where this mount's imports are remembered, and those of the last run
    recent: Option<(PathBuf, Vec<String>)>,
    /// Where the scene's imports are remembered ([`ModelAssetsOverride::scene`]), and those of its last
    /// run when it has one
    scene: Option<(PathBuf, Option<Vec<String>>)>,
    /// The keys imported so far, in order
    imported: Vec<String>,
    /// The instance the bundles' paths start at
    root: Option<InstanceId>,
    /// The manifest's aliases of this mount not asked for yet: each key with the path of the model it copies ([`aliases_in`],
    /// [`requested`])
    aliases: BTreeMap<String, String>,
    /// A loopback client's copies of the server's instances where bundles wait (the server's mount's, sent at the join or in a
    /// tree): its server imports them when the client looks, and the copy takes what that made (src/loopback/lazy.rs)
    remote: FxHashMap<InstanceId, Vec<String>>,
    /// The tags of the bundles' instances (CollectionService: [`import_tagged`]), read when first asked for
    tags: Option<Box<TagIndex>>,
    /// rur.json `modelAssets.policy`, until it is asked about the aliases ([`withhold_by_policy`]): the module, by its
    /// instance path (`Service.Folder.Module`)
    policy: Option<String>,
    /// rur.json `modelAssets.policy` as the mount read it (a loopback client asks it too: [`share_aliases`])
    policy_setting: Option<String>,
}

fn folder(engine: &Engine, parent: InstanceId, name: &str) -> InstanceId {
    let mut state = engine.state.borrow_mut();
    // Materialize the Studio skeleton first so it cannot add duplicates after the real bundles.
    super::materialize(&mut state, &engine.reflection, parent);
    if let Some(child) = state.dom.find_child(parent, name.as_bytes()) {
        return child;
    }
    let class = engine.reflection.class_id("Folder").unwrap();
    let child = core::create_named(&mut state, &engine.reflection, class, name);
    let before = state.dom.at(parent).children.len();
    state.dom.attach(child, parent);
    drop(state);
    made_here(engine, parent, before);
    child
}

/// `parent` got children past `before` that the mount made where a script asked (an alias's folders and copy): on a loopback
/// server they replicate as the server's new instances do (loopback/lazy.rs `materialized`), as the game's installer's copy on
/// a server reaches its clients
fn made_here(engine: &Engine, parent: InstanceId, before: usize) {
    if engine.loopback.borrow().is_some() {
        crate::loopback::lazy::materialized(engine, parent, before);
    }
}

/// A loopback client's share of its server's mount (loopback/replicate.rs join): its copy of the mount's root (`to_client`) and
/// the manifest's aliases, so that a client script asking for an alias's path makes the alias there as the game's installer
/// does on a client (a copy of the model of its own, the model's bundle imported on the server first: loopback/lazy.rs), while
/// a server script's request makes the server's, which replicates. Each side's aliases not asked for yet are its own.
pub fn share_aliases(server: &Engine, client: &Engine, to_client: &dyn Fn(InstanceId) -> Option<InstanceId>) {
    let (root, project) = {
        let state = server.state.borrow();
        let assets = &state.project.model_assets;
        (assets.root, assets.project.clone())
    };
    let Some(copy) = root.and_then(to_client) else { return };
    let aliases = aliases_in(&project);
    if aliases.is_empty() {
        return;
    }
    // (each side asks the policy module in its own VM, as each side's installer does)
    let policy = server.state.borrow().project.model_assets.policy_setting.clone();
    let mut state = client.state.borrow_mut();
    state.project.model_assets.root = Some(copy);
    state.project.model_assets.aliases = aliases;
    state.project.model_assets.policy = policy.clone();
    state.project.model_assets.policy_setting = policy;
}

/// Mounts the manifest's bundle folders (rur.json `modelAssets`, or `chosen`'s mount and prefixes;
/// a `*` prefix selects every bundle).
pub fn mount(engine: &Engine, roots: &[String], chosen: &ModelAssetsOverride) {
    let config = project_setting(roots, "modelAssets").unwrap_or(serde_json::Value::Null);
    let Some(mount) = chosen.mount.as_deref().or(config["mount"].as_str()) else { return };
    let prefixes: Vec<String> = match &chosen.prefixes {
        Some(prefixes) => prefixes.clone(),
        None => config["prefixes"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect(),
    };
    let Some(project) = roots.iter().map(Path::new).filter_map(Path::parent)
        .find(|root| {
            crate::files::note(&root.join(MANIFEST));
            root.join(MANIFEST).is_file()
        }) else {
        engine.warn(NO_MANIFEST);
        return;
    };
    let mut source = engine.take_bundle_source().unwrap_or_else(|| Box::new(AssetWorker::new(&engine.options.repo, engine.options.offline)));
    let catalog = match crate::timing::time("bundles: catalog", || source.catalog(project)) {
        Ok(catalog) => catalog,
        Err(error) => { engine.warn(format!("modelAssets: {error}")); return; }
    };
    let mut segments = mount.split('.');
    let Some(service) = segments.next() else { return };
    let Ok(mut parent) = services::get_service(engine, engine.world().game, service) else { return };
    for name in segments { parent = folder(engine, parent, name); }
    let chosen_key = |key: &str| prefixes.iter().any(|prefix| prefix == "*" || key == prefix || key.strip_prefix(prefix.as_str()).is_some_and(|rest| rest.starts_with('/')));
    let mut aliases = aliases_in(project);
    let selected = catalog.iter().map(String::as_str).filter(|key| chosen_key(key) && !aliases.contains_key(*key));
    let shape = source.shape();
    let pending = place_all(engine, parent, selected, shape);
    aliases.retain(|key, _| chosen_key(key));
    let (recent, scene) = recent_lists(&engine.options.repo, project, mount, &prefixes, chosen.scene.as_deref());
    let reflection = engine.reflection.clone();
    let decoding = ahead(&recent, &scene).and_then(|keys| {
        let selected: FxHashSet<&str> = pending.values().flatten().map(String::as_str).collect();
        let files: Vec<(String, PathBuf)> = keys
            .iter()
            .filter(|key| selected.contains(key.as_str()))
            .filter_map(|key| source.cached(project, key).map(|path| (key.clone(), path)))
            .filter(|(_, path)| kept_plan(path).is_none())
            .collect();
        Decoding::start(files, reflection)
    });
    let policy = config["policy"].as_str().map(str::to_string);
    engine.state.borrow_mut().project.model_assets = ModelAssets { source: Some(source), shape, project: project.into(), pending, decoding, recent, scene, imported: Vec::new(), root: Some(parent), aliases, remote: FxHashMap::default(), tags: None, policy: policy.clone(), policy_setting: policy };
    // (an instance freed takes the bundles waiting at it along: nothing imports them, or reads their tags, any more)
    engine.hooks.borrow_mut().instance_freed.push(Box::new(|state, id| {
        let assets = &mut state.project.model_assets;
        if !assets.pending.is_empty() {
            assets.pending.remove(&id);
        }
    }));
}

/// The folders of bundles `keys` below `parent` (as a game's installer makes a path's folders), with
/// the bundles waiting at each: a bundle at the placeholder of its last segment (one
/// a [`BundleShape::Uploaded`] source fills becomes the bundle's instance: [`flags::BUNDLE_ROOT`]),
/// a loose bundle at the folder its members go into.
fn place_all<'a>(engine: &Engine, parent: InstanceId, keys: impl Iterator<Item = &'a str>, shape: BundleShape) -> FxHashMap<InstanceId, Vec<String>> {
    let mut pending: FxHashMap<InstanceId, Vec<String>> = FxHashMap::default();
    for key in keys {
        let mut target = parent;
        for name in key.split('/').filter(|name| *name != LOOSE) {
            target = folder(engine, target, name);
        }
        let mut state = engine.state.borrow_mut();
        if shape == BundleShape::Uploaded && !is_loose(key) {
            state.dom.at_mut(target).set_flag(flags::BUNDLE_ROOT, true);
        }
        mark_above(&mut state, target);
        pending.entry(target).or_default().push(key.to_owned());
    }
    pending
}

/// Marks `id` and its ancestors [`flags::LAZY_ABOVE`], up to the first marked already: bundles wait below them, so a move of one
/// into a world imports them first ([`before_parent`]), as a lazily imported plan's roots are made whole first
fn mark_above(state: &mut State, id: InstanceId) {
    let mut current = Some(id);
    while let Some(node) = current {
        let instance = state.dom.at_mut(node);
        if instance.has(flags::LAZY_ABOVE) {
            break;
        }
        instance.set_flag(flags::LAZY_ABOVE, true);
        current = instance.parent;
    }
}

/// `ree serve --warm`: the plans of the bundles the last recordings of this mount imported
/// (`recent-*.txt`, as [`mount`] chooses the mount and prefixes), read or converted into this
/// thread's kept store on the thread pool, so the next recording takes them from memory. Bundles
/// the source would have to fetch are left to the recordings. Returns how many of them are kept now and
/// how many were read for it (the rest were kept already).
pub fn warm(repo: &Path, roots: &[String], chosen: &ModelAssetsOverride, reflection: &Reflection) -> (usize, usize) {
    use rayon::prelude::*;
    let Some(store) = store() else { return (0, 0) };
    let config = project_setting(roots, "modelAssets").unwrap_or(serde_json::Value::Null);
    let Some(mount) = chosen.mount.as_deref().or(config["mount"].as_str()) else { return (0, 0) };
    let prefixes: Vec<String> = match &chosen.prefixes {
        Some(prefixes) => prefixes.clone(),
        None => config["prefixes"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect(),
    };
    let Some(project) = roots.iter().map(Path::new).filter_map(Path::parent).find(|root| root.join(MANIFEST).is_file()) else { return (0, 0) };
    let Some(recent) = recent_file(repo, project, mount, &prefixes, None) else { return (0, 0) };
    let keys: Vec<String> = std::fs::read_to_string(&recent).map(|text| text.lines().filter(|line| !line.is_empty()).map(str::to_string).collect()).unwrap_or_default();
    let mut source = AssetWorker::new(repo, true);
    let cached: Vec<PathBuf> = keys.iter().filter_map(|key| source.cached(project, key)).collect();
    let files: Vec<&PathBuf> = cached.iter().filter(|path| kept_plan(path).is_none()).collect();
    let read = files
        .par_iter()
        .filter(|path| {
            // (one whose reading noted something is left for the import, which reports it)
            let Ok((plan, notes)) = convert_file(reflection, path) else { return false };
            if !notes.is_empty() {
                return false;
            }
            let Some(stamp) = file_stamp(path) else { return false };
            let plan = crate::alloc::long_lived(|| Arc::new(plan.compacted()));
            store.lock().is_ok_and(|mut kept| {
                crate::alloc::long_lived(|| kept.insert(path.to_path_buf(), (stamp, plan)));
                true
            })
        })
        .count();
    (cached.iter().filter(|path| kept_plan(path).is_some()).count(), read)
}

impl ModelAssets {
    /// Bundles wait to import below `id`
    pub fn waits_at(&self, id: InstanceId) -> bool {
        self.pending.contains_key(&id)
    }

    /// The instances where bundles wait to import
    pub(crate) fn waiting(&self) -> impl Iterator<Item = InstanceId> + '_ {
        self.pending.keys().copied()
    }

    /// A loopback client's copy `id` of a server instance where bundles wait: whether its server imports them when the client
    /// looks ([`ModelAssets::remote`])
    #[inline]
    pub(crate) fn waits_remotely(&self, id: InstanceId) -> bool {
        !self.remote.is_empty() && self.remote.contains_key(&id)
    }

    /// The keys of the bundles that wait at `id` (on a loopback client, at its server's instance: [`ModelAssets::remote`])
    pub(crate) fn waiting_keys(&self, id: InstanceId) -> Option<&Vec<String>> {
        self.pending.get(&id).or_else(|| self.remote.get(&id))
    }

    /// No bundle waits here, nor on a loopback client's server for a copy it holds
    #[inline]
    pub(crate) fn idle(&self) -> bool {
        self.pending.is_empty() && self.remote.is_empty()
    }

    /// Whether any manifest aliases are waiting to be created on request
    #[inline]
    pub(crate) fn has_aliases(&self) -> bool {
        !self.aliases.is_empty()
    }

    /// Notes which bundles wait (`keys`; none: no more) on a loopback client's server at the instance the client's `id` is a copy of
    pub(crate) fn set_remote(&mut self, id: InstanceId, keys: Option<Vec<String>>) {
        match keys.filter(|keys| !keys.is_empty()) {
            Some(keys) => {
                self.remote.insert(id, keys);
            }
            None => {
                if !self.remote.is_empty() {
                    self.remote.remove(&id);
                }
            }
        }
    }
}

/// Before the children of `id` are looked at: the bundles waiting there import, the one `id` stands
/// for first (it becomes that bundle's instance), then the loose ones whose members go into it.
pub fn materialize(engine: &Engine, id: InstanceId) {
    import(engine, id, false);
}

/// Before a script finds, tests or touches `id`, a bundle's placeholder ([`flags::BUNDLE_ROOT`]): it
/// becomes the bundle's instance (class, properties, attributes, tags, children) in place, so no
/// script sees a Folder where the game has the bundle's instance, and one that holds it holds that
/// instance; loose bundles whose members go into it wait until a script looks inside it.
pub fn reveal(engine: &Engine, id: InstanceId) {
    import(engine, id, true);
}

fn import(engine: &Engine, id: InstanceId, own_only: bool) {
    // (a loopback client's copy of a server instance where bundles wait: the server imports them, and the copy takes what that
    // made)
    if engine.state.borrow().project.model_assets.waits_remotely(id) {
        crate::loopback::lazy::import_on_server(engine, id, own_only);
        return;
    }
    // (a freed instance's bundles are gone with it; a destroyed one a script still holds takes its own bundle's root, as the
    // game's destroyed instance holds it: its class and values, none of what was below it, the loose bundles' members none)
    let destroyed: Option<Vec<String>> = {
        let mut state = engine.state.borrow_mut();
        let state = &mut *state;
        let flags_of = state.dom.get(id).map(|instance| instance.flags);
        let assets = &mut state.project.model_assets;
        match flags_of {
            None => {
                assets.pending.remove(&id);
                return;
            }
            Some(held) if held & flags::DESTROYED != 0 && assets.pending.contains_key(&id) && assets.source.is_some() => {
                let own: Vec<String> = assets.pending.remove(&id).unwrap_or_default().into_iter().filter(|key| !is_loose(key)).collect();
                state.dom.at_mut(id).set_flag(flags::BUNDLE_ROOT, false);
                Some(own)
            }
            Some(_) => None,
        }
    };
    if let Some(own) = destroyed {
        import_root(engine, engine, id, &own);
        // (a loopback server's: its client's copy takes the root too)
        if engine.loopback.borrow().is_some() {
            crate::loopback::lazy::bundle_imported(engine, id, &[]);
        }
        return;
    }
    let (keys, mut source, project, decoding, shape) = {
        let mut state = engine.state.borrow_mut();
        let state = &mut *state;
        let assets = &mut state.project.model_assets;
        let Some(pending) = assets.pending.get_mut(&id) else {
            if own_only {
                state.dom.at_mut(id).set_flag(flags::BUNDLE_ROOT, false);
            }
            return;
        };
        // (an import under way, whose events ran a script: this waits for the next look)
        if assets.source.is_none() {
            return;
        }
        let keys: Vec<String> = if own_only {
            let own = pending.iter().filter(|key| !is_loose(key)).cloned().collect();
            pending.retain(|key| is_loose(key));
            own
        } else {
            // (the bundle `id` stands for before the members other bundles put in it)
            let mut keys = std::mem::take(pending);
            crate::sort::by_key(&mut keys, |key| is_loose(key));
            keys
        };
        if pending.is_empty() {
            assets.pending.remove(&id);
        }
        state.dom.at_mut(id).set_flag(flags::BUNDLE_ROOT, false);
        if keys.is_empty() {
            return;
        }
        let source = assets.source.take().expect("checked");
        assets.imported.extend(keys.iter().cloned());
        (keys, source, assets.project.clone(), assets.decoding.clone(), assets.shape)
    };
    // (a loopback server: the children `id` had, so its client's copy takes what the import made and took out, and nothing else)
    let before: Option<Vec<InstanceId>> = engine.loopback.borrow().is_some().then(|| engine.state.borrow().dom.at(id).children.to_vec());
    for key in keys {
        let ahead = crate::timing::time("bundles: decoded ahead", || decoding.as_ref().and_then(|decoding| decoding.take(&key)));
        let result = match ahead {
            // (a plan kept across runs is copied to this thread's long-lived heap: crate::alloc)
            Some((path, converted)) => converted.map(|(plan, notes)| (path.clone(), kept_unless_noted(engine, &path, plan, &notes))),
            None => crate::timing::time("bundles: fetch", || source.bundle(&project, &key)).and_then(|path| plan_for(engine, &path).map(|plan| (path, plan))),
        };
        match &result {
            Ok((path, _)) => crate::files::note(path),
            Err(error) => {
                crate::files::note_unchecked("a bundle failed to load");
                crate::output::diagnostic(&format!("ree: bundle {key} did not load: {error}"));
            }
        }
        match result.map(|(_, plan)| plan) {
            Ok(plan) => install(engine, id, &key, &plan, shape),
            Err(error) => engine.warn(format!("modelAssets {key}: {error}")),
        }
    }
    engine.state.borrow_mut().project.model_assets.source = Some(source);
    // (a loopback server's instance its client holds a copy of: the copy takes what the import made)
    if let Some(before) = before {
        crate::loopback::lazy::bundle_imported(engine, id, &before);
    }
}

/// Before `id` moves under `parent` (lua/instance.rs set_parent): the bundles waiting at `parent` (its own, when it is a
/// placeholder, and the loose ones whose members go into it) import first, so they come before `id`, as in the game, where they
/// are in place (and a placeholder is the bundle's instance before it holds anything); and a subtree in
/// which bundles wait that enters a world (the Workspace, a WorldModel, JointsService) imports them first, as the world's walks,
/// its queries and the recorder read it whole with no script looking (its events then include them, as a plan region's do: the
/// move makes it whole first). The folders above where it goes are marked as holding them ([`mark_above`]).
pub fn before_parent(engine: &Engine, id: InstanceId, parent: InstanceId) {
    let enters = {
        let mut state = engine.state.borrow_mut();
        if state.project.model_assets.idle() {
            return;
        }
        let (Some(moving), Some(_)) = (state.dom.get(id), state.dom.get(parent)) else { return };
        let holds = moving.flags & (flags::LAZY_ABOVE | flags::BUNDLE_ROOT) != 0;
        let enters = holds && (state.dom.is_home(parent) || state.dom.home(parent).is_some());
        // (entering or leaving the DataModel while CollectionService signals are connected: the tags they listen for)
        let listened = if holds { crossing_tags(&state, id, crate::services::in_data_model(&state, parent)) } else { Vec::new() };
        if holds {
            mark_above(&mut state, parent);
        }
        (enters, listened)
    };
    let (enters, listened) = enters;
    before_child(engine, parent);
    if enters {
        entering_world(engine, id);
    }
    if !listened.is_empty() {
        crossing_listened(engine, id, &listened);
    }
}

/// Before `id` leaves its parent for none (lua/instance.rs set_parent with no parent, as `Parent = nil` and Remove do, and
/// Destroy at the instance it destroys, as ClearAllChildren does at each child; a loopback client's copy the same way when its
/// server's instance goes): a subtree in which bundles wait that leaves the DataModel while GetInstanceRemovedSignal is connected
/// imports first the bundles whose instances carry a tag it listens for, so the signal fires for those instances as the game's
/// does ([`crossing_listened`])
pub fn before_leaving(engine: &Engine, id: InstanceId) {
    let listened = {
        let state = engine.state.borrow();
        if state.project.model_assets.idle() {
            return;
        }
        let Some(moving) = state.dom.get(id) else { return };
        if moving.flags & (flags::LAZY_ABOVE | flags::BUNDLE_ROOT) == 0 || moving.parent.is_none() {
            return;
        }
        crossing_tags(&state, id, false)
    };
    if !listened.is_empty() {
        crossing_listened(engine, id, &listened);
    }
}

/// The tags the CollectionService signals connected for `id`'s subtree crossing the DataModel's edge listen for, when it is to be
/// in the DataModel (`will`) and is not now, or the other way (none when it stays on its side, or no signal is connected)
fn crossing_tags(state: &State, id: InstanceId, will: bool) -> Vec<Str> {
    if !state.collection.tagged_signals() || crate::services::in_data_model(state, id) == will {
        return Vec::new();
    }
    crate::services::listened_tags(state, will)
}

/// The bundles waiting in `id`'s subtree whose instances carry one of `tags`, imported before the subtree enters or leaves the
/// DataModel, so the CollectionService signals connected for them fire for those instances as the game's do (a loopback
/// client's copy is imported by its server: its tags are the server's to read)
fn crossing_listened(engine: &Engine, id: InstanceId, tags: &[Str]) {
    let mut waiting: Vec<(InstanceId, Vec<String>)> = Vec::new();
    {
        let state = engine.state.borrow();
        let assets = &state.project.model_assets;
        let mut stack = vec![id];
        while let Some(node) = stack.pop() {
            let Some(instance) = state.dom.get(node) else { continue };
            if let Some(keys) = assets.waiting_keys(node) {
                waiting.push((node, keys.clone()));
            }
            stack.extend(instance.children.iter().copied().filter(|&child| state.dom.at(child).flags & (flags::LAZY_ABOVE | flags::BUNDLE_ROOT) != 0));
        }
    }
    if waiting.is_empty() {
        return;
    }
    let mut keys: Vec<String> = waiting.iter().flat_map(|(_, keys)| keys.iter().cloned()).collect();
    crate::sort::ord(&mut keys);
    keys.dedup();
    let remote = engine.state.borrow().project.model_assets.waits_remotely(waiting[0].0);
    let known = match remote.then(|| engine.peer_server()).flatten() {
        Some((_, server)) => tags_for(&server, &keys),
        None => tags_for(engine, &keys),
    };
    let wanted: Vec<String> = tags.iter().map(|tag| String::from_utf8_lossy(tag.as_bytes()).into_owned()).collect();
    for (node, keys) in waiting {
        if keys.iter().any(|key| known.get(key).is_some_and(|held| held.iter().any(|tag| wanted.contains(tag)))) {
            materialize(engine, node);
        }
    }
}

/// Before something is parented to `parent` (a move, [`before_parent`], or `Instance.new` with a parent): the bundles waiting at
/// `parent` (its own when it is a placeholder, the loose ones whose members go into it) import first, so they come before it,
/// as in the game, where they are in place
pub fn before_child(engine: &Engine, parent: InstanceId) {
    let waiting = {
        let state = engine.state.borrow();
        let assets = &state.project.model_assets;
        !assets.idle() && (state.dom.get(parent).is_some_and(|target| target.has(flags::BUNDLE_ROOT)) || assets.waits_at(parent) || assets.waits_remotely(parent))
    };
    if waiting {
        materialize(engine, parent);
    }
}

/// The bundles waiting in `id`'s subtree, imported (on a loopback client, by its server), each before what is below it, in the
/// tree's order: the walk follows the instances marked as holding them ([`mark_above`])
fn entering_world(engine: &Engine, id: InstanceId) {
    let mut stack = vec![id];
    while let Some(node) = stack.pop() {
        if engine.state.borrow().dom.get(node).is_none() {
            continue;
        }
        materialize(engine, node);
        let state = engine.state.borrow();
        let dom = &state.dom;
        stack.extend(dom.at(node).children.iter().rev().copied().filter(|&child| dom.at(child).flags & (flags::LAZY_ABOVE | flags::BUNDLE_ROOT) != 0));
    }
}

/// The tags the instances of each bundle carry (CollectionService: [`import_tagged`]), learned once and kept in the state dir
/// (`model-bundles/tags.json`): by the asset version the bundle's manifest line pins (`v:asset-<id>-v<version>`: a version's
/// file never changes, so its tags hold for good and no source is asked for that bundle again, whatever kind it is), else by
/// its file (`f:<path>|<length>|<time>`, for a key no manifest line names)
#[derive(Default)]
struct TagIndex {
    file: Option<PathBuf>,
    entries: FxHashMap<String, Vec<String>>,
    /// By key, in this engine: the tags known (a key whose bundle could not be read is not here: it is asked again)
    keys: FxHashMap<String, Vec<String>>,
    /// The keys a warning named already in this engine
    warned: FxHashSet<String>,
    /// The keys whose bundles could not be read, with when: asked again once [`TAG_RETRY`] has passed (a game's start asks
    /// GetTagged tens of times; an offline run that cannot fetch a bundle at the first would ask its worker each time)
    failed: FxHashMap<String, std::time::Instant>,
    /// Entries learned in this engine: the state dir's index is written again
    learned: bool,
    /// By key, the asset version its manifest line pins (an entry's identity), read once
    versions: Option<FxHashMap<String, String>>,
}

impl TagIndex {
    fn load(file: PathBuf) -> TagIndex {
        // (a cache of what the bundle files hold, which runs note themselves: the index is not noted; one that does not read
        // as an index is none)
        let entries = read_tag_entries(&file);
        TagIndex { file: Some(file), entries, ..Default::default() }
    }

    /// Writes what it learned into the state dir's index, with what another run wrote there since. A version's entry stays for
    /// good, whichever manifest named it (the state dir is shared by the projects and branches run from it, and a version's tags
    /// never change; the version entries of the game's ~1,100 bundles are ~100 KB, so tens of releases of each stay a few MB); a file's entry
    /// stays only while that file is there as it was (an older stamp of a path that is still there goes too)
    fn save(&self) {
        let Some(file) = self.file.as_ref().filter(|_| self.learned) else { return };
        let mut entries = read_tag_entries(file);
        entries.extend(self.entries.iter().map(|(entry, tags)| (entry.clone(), tags.clone())));
        entries.retain(|entry, _| entry.strip_prefix("f:").is_none_or(file_entry_current));
        let mut sorted: Vec<(&String, &Vec<String>)> = entries.iter().collect();
        crate::sort::by_key(&mut sorted, |(entry, _)| (*entry).clone());
        let map: serde_json::Map<String, serde_json::Value> = sorted.into_iter().map(|(entry, tags)| (entry.clone(), json!(tags))).collect();
        if let Some(directory) = file.parent() {
            let _ = std::fs::create_dir_all(directory);
        }
        if let Ok(bytes) = serde_json::to_vec(&map) {
            let _ = crate::files::write_atomic(file, &bytes);
        }
    }
}

/// How long a bundle whose tags could not be read waits before a lookup asks for it again ([`TagIndex::failed`]): a failure may
/// pass (a download that failed, a bundle another run fetches meanwhile), so it is not kept for the engine's life, but a game's
/// start asks GetTagged tens of times, and asking at each made the game's loopback boot 12.2 s against 8.2 (offline, its
/// worker asked for 272 missing bundles at each lookup)
const TAG_RETRY: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(10) };

/// The entries of the tag index in `file` (none when it is missing or does not read as one)
fn read_tag_entries(file: &Path) -> FxHashMap<String, Vec<String>> {
    std::fs::read(file).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// Whether a file entry (`<path>|<length>|<time>`) is of the file as it is now
fn file_entry_current(entry: &str) -> bool {
    let mut parts = entry.rsplitn(3, '|');
    let (Some(time), Some(length), Some(path)) = (parts.next(), parts.next(), parts.next()) else { return false };
    file_stamp(Path::new(path)).is_some_and(|stamp| stamp.len.to_string() == length && stamp.modified.to_string() == time)
}

/// A bundle file's entry in the tag index, as it is now
fn file_entry(path: &Path) -> Option<String> {
    file_stamp(path).map(|stamp| format!("f:{}|{}|{}", path.display(), stamp.len, stamp.modified))
}

/// The tags the instances of each of bundles `keys` carry, for those known or read now: from this engine's answers, the index
/// by the asset version a key's manifest line pins, the index by file, else the bundle's plan (read or converted on the
/// thread pool; a bundle the source does not hold is fetched, [`BundleSource::fetch_many`]). A bundle that cannot be read is
/// left out (asked again next time), noted for a prepared run (its missing file, or unchecked when the source cannot name it)
/// and named in one warning a key.
pub(crate) fn tags_for(engine: &Engine, keys: &[String]) -> FxHashMap<String, Vec<String>> {
    let mut known: FxHashMap<String, Vec<String>> = FxHashMap::default();
    let (unknown, source, project) = {
        let mut state = engine.state.borrow_mut();
        let assets = &mut state.project.model_assets;
        let project = assets.project.clone();
        let index = assets.tags.get_or_insert_with(|| Box::new(TagIndex::load(crate::state_dir(&engine.options.repo).join("model-bundles").join("tags.json"))));
        if index.versions.is_none() {
            // (with the source's shape: a members file holds the root's children alone, not its tags, so its tags are not an
            // uploaded file's)
            let shape = match assets.shape {
                BundleShape::Uploaded => "uploaded",
                BundleShape::Members => "members",
            };
            let versions = Manifest::read(&project)
                .map(|manifest| manifest.entries.keys().filter_map(|key| manifest.file_name(key).map(|name| (key.clone(), format!("v:{shape}:{}", name.trim_end_matches(".rbxm"))))).collect())
                .unwrap_or_default();
            index.versions = Some(versions);
        }
        let mut unknown = Vec::new();
        for key in keys {
            if let Some(tags) = index.keys.get(key) {
                known.insert(key.clone(), tags.clone());
                continue;
            }
            let version = index.versions.as_ref().and_then(|versions| versions.get(key).cloned());
            if let Some(tags) = version.and_then(|version| index.entries.get(&version).cloned()) {
                index.keys.insert(key.clone(), tags.clone());
                known.insert(key.clone(), tags);
                continue;
            }
            // (one that could not be read a moment ago is not asked for again yet: TAG_RETRY says why)
            if index.failed.get(key).is_some_and(|at| at.elapsed() < TAG_RETRY) {
                continue;
            }
            unknown.push(key.clone());
        }
        if unknown.is_empty() {
            return known;
        }
        (unknown, assets.source.take(), project)
    };
    // (an import under way holds the source: the rest are not known yet)
    let Some(mut source) = source else { return known };
    // their files: what the source holds without fetching, then the rest fetched
    let mut files: Vec<Option<PathBuf>> = unknown.iter().map(|key| source.cached(&project, key)).collect();
    let missing: Vec<usize> = (0..unknown.len()).filter(|&index| files[index].is_none()).collect();
    let mut failed: Vec<(String, String, Option<PathBuf>)> = Vec::new();
    if !missing.is_empty() {
        // (each file fetched once: two manifest lines that pin one version name one file, which two workers must not write at
        // once)
        let expected: Vec<Option<PathBuf>> = missing.iter().map(|&index| source.expected(&project, &unknown[index])).collect();
        let mut first: FxHashMap<PathBuf, usize> = FxHashMap::default();
        let mut fetch: Vec<usize> = Vec::new();
        for (at, path) in expected.iter().enumerate() {
            match path {
                Some(path) if first.contains_key(path) => {}
                Some(path) => {
                    first.insert(path.clone(), at);
                    fetch.push(at);
                }
                None => fetch.push(at),
            }
        }
        let keys: Vec<String> = fetch.iter().map(|&at| unknown[missing[at]].clone()).collect();
        let fetched = crate::timing::time("bundles: fetch for tags", || source.fetch_many(&project, &keys));
        let mut results: Vec<Option<Result<PathBuf, String>>> = vec![None; missing.len()];
        for (&at, result) in fetch.iter().zip(fetched) {
            results[at] = Some(result);
        }
        for at in 0..missing.len() {
            let result = match &results[at] {
                Some(result) => result.clone(),
                None => expected[at].as_ref().and_then(|path| first.get(path)).and_then(|&lead| results[lead].clone()).unwrap_or_else(|| Err("not fetched".into())),
            };
            let index = missing[at];
            match result {
                Ok(path) => files[index] = Some(path),
                Err(error) => failed.push((unknown[index].clone(), error, expected[at].clone())),
            }
        }
    }
    engine.state.borrow_mut().project.model_assets.source = Some(source);
    // each file's tags: its entry, else its plan
    let found: Vec<(usize, PathBuf)> = files.into_iter().enumerate().filter_map(|(index, file)| file.map(|file| (index, file))).collect();
    let entries: Vec<Option<String>> = found.iter().map(|(_, path)| {
        crate::files::note(path);
        file_entry(path)
    }).collect();
    let mut tags: Vec<Option<Vec<String>>> = {
        let state = engine.state.borrow();
        let index = state.project.model_assets.tags.as_ref();
        entries.iter().map(|entry| entry.as_ref().and_then(|entry| index.and_then(|index| index.entries.get(entry).cloned()))).collect()
    };
    let read: Vec<usize> = (0..found.len()).filter(|&at| tags[at].is_none()).collect();
    if !read.is_empty() {
        use rayon::prelude::*;
        let reflection: &Reflection = &engine.reflection;
        let results: Vec<(usize, Result<Vec<String>, String>)> = crate::timing::time("bundles: tags read", || {
            read.par_iter()
                .map(|&at| (at, convert_file(reflection, &found[at].1).map(|(plan, _)| plan.tag_names().iter().map(|tag| String::from_utf8_lossy(tag).into_owned()).collect())))
                .collect()
        });
        for (at, result) in results {
            match result {
                Ok(read) => tags[at] = Some(read),
                Err(error) => failed.push((unknown[found[at].0].clone(), error, Some(found[at].1.clone()))),
            }
        }
    }
    {
        let mut state = engine.state.borrow_mut();
        if let Some(index) = state.project.model_assets.tags.as_mut() {
            for (at, (key_index, _)) in found.iter().enumerate() {
                let Some(held) = tags[at].take() else { continue };
                let key = &unknown[*key_index];
                let version = index.versions.as_ref().and_then(|versions| versions.get(key).cloned());
                for entry in [version, entries[at].clone()].into_iter().flatten() {
                    if index.entries.get(&entry) != Some(&held) {
                        index.entries.insert(entry, held.clone());
                        index.learned = true;
                    }
                }
                index.failed.remove(key);
                index.keys.insert(key.clone(), held.clone());
                known.insert(key.clone(), held);
            }
            let now = std::time::Instant::now();
            for (key, _, _) in &failed {
                index.failed.insert(key.clone(), now);
            }
        }
    }
    tags_unread(engine, failed);
    known
}

/// Bundles whose tags could not be read (each key, why, and the file it would be in): noted for a prepared run (a missing file
/// stales it once it is there; a source that cannot name the file leaves the run unchecked) and named once in this engine in a
/// warning, as an import that fails is
fn tags_unread(engine: &Engine, failed: Vec<(String, String, Option<PathBuf>)>) {
    if failed.is_empty() {
        return;
    }
    for (_, _, expected) in &failed {
        match expected {
            Some(path) => crate::files::note(path),
            None => crate::files::note_unchecked("a bundle's tags could not be read"),
        }
    }
    let fresh: Vec<(String, String)> = {
        let mut state = engine.state.borrow_mut();
        let Some(index) = state.project.model_assets.tags.as_mut() else { return };
        failed.into_iter().filter(|(key, _, _)| index.warned.insert(key.clone())).map(|(key, error, _)| (key, error)).collect()
    };
    let Some((first, error)) = fresh.first() else { return };
    let named: Vec<&str> = fresh.iter().take(5).map(|(key, _)| key.as_str()).collect();
    let more = if fresh.len() > named.len() { format!(" and {} more", fresh.len() - named.len()) } else { String::new() };
    let message = format!(
        "modelAssets: the tags of {} bundle(s) could not be read, so CollectionService does not find their tagged instances ({}{more}; {first}: {error})",
        fresh.len(),
        named.join(", ")
    );
    crate::output::diagnostic(&format!("ree: {message}"));
    engine.warn(message);
}

/// The instances where bundles wait whose instances carry `tag` (any tag: None), each once, in the order of their keys: only
/// those alive in the DataModel (GetTagged lists nothing else) that `visible` allows (a loopback client's lookup: the server's
/// that it holds copies of)
pub(crate) fn tagged_waiting(engine: &Engine, tag: Option<&str>, visible: &dyn Fn(&State, InstanceId) -> bool) -> Vec<InstanceId> {
    let carry = |held: &[String]| match tag {
        Some(tag) => held.iter().any(|name| name == tag),
        None => !held.is_empty(),
    };
    // (each waiting bundle's key once, in order, and the waiting (key, instance) pairs by the key's place: no key copied for each
    // pair; whether each key's bundle carries the tag, from the tags this engine knows already)
    let (keys, waiting, mut carries) = {
        let state = engine.state.borrow();
        let assets = &state.project.model_assets;
        let mut waiting: Vec<(&str, InstanceId)> = assets
            .pending
            .iter()
            .filter(|&(&id, _)| state.dom.get(id).is_some_and(|instance| instance.flags & flags::DESTROYED == 0) && crate::services::in_data_model(&state, id) && visible(&state, id))
            .flat_map(|(&id, keys)| keys.iter().map(move |key| (key.as_str(), id)))
            .collect();
        if waiting.is_empty() {
            return Vec::new();
        }
        crate::sort::ord(&mut waiting);
        let mut keys: Vec<String> = Vec::new();
        let waiting: Vec<(usize, InstanceId)> = waiting
            .into_iter()
            .map(|(key, id)| {
                if keys.last().is_none_or(|last| last != key) {
                    keys.push(key.to_string());
                }
                (keys.len() - 1, id)
            })
            .collect();
        let known = assets.tags.as_ref().map(|index| &index.keys);
        let carries: Vec<Option<bool>> = keys.iter().map(|key| known.and_then(|known| known.get(key)).map(|held| carry(held))).collect();
        (keys, waiting, carries)
    };
    // (the keys this engine knows no tags of yet: read, or fetched and read, as tags_for does for every key it is given)
    let unknown: Vec<String> = keys.iter().zip(&carries).filter(|(_, known)| known.is_none()).map(|(key, _)| key.clone()).collect();
    if !unknown.is_empty() {
        let tags = tags_for(engine, &unknown);
        for (key, carries) in keys.iter().zip(carries.iter_mut()) {
            if carries.is_none() {
                *carries = Some(tags.get(key).is_some_and(|held| carry(held)));
            }
        }
    }
    let mut seen = FxHashSet::default();
    let mut out = Vec::new();
    for (key, id) in waiting {
        if carries[key] == Some(true) && seen.insert(id) {
            out.push(id);
        }
    }
    out
}

/// Before CollectionService lists instances by tag (GetTagged: `tag`; GetAllTags: any, None): the waiting bundles whose
/// instances carry it import first, as a look inside each would (a loopback client's server imports those it holds copies of),
/// so the list holds what the game has in place
pub fn import_tagged(engine: &Engine, tag: Option<&str>) {
    let (idle, remote) = {
        let state = engine.state.borrow();
        let assets = &state.project.model_assets;
        (assets.pending.is_empty(), !assets.remote.is_empty())
    };
    if remote {
        crate::loopback::lazy::import_tagged_on_server(engine, tag);
    }
    if idle {
        return;
    }
    for id in tagged_waiting(engine, tag, &|_, _| true) {
        materialize(engine, id);
    }
}

/// A destroyed placeholder `id` (of `target`) a script still holds: its own bundle (the first of `keys` that is not loose) from
/// `from`'s source, its root's class, values, attributes and tags taken as the game's destroyed instance holds them, nothing below
/// it made, no event (a bundle that is no one instance, or a source's members, leave the folder as it is). `from` is `target`
/// itself, or a loopback client's server, whose source the client's bundles come from.
pub(crate) fn import_root(from: &Engine, target: &Engine, id: InstanceId, keys: &[String]) {
    let clear = || {
        if let Some(instance) = target.state.borrow_mut().dom.get_mut(id) {
            instance.set_flag(flags::BUNDLE_ROOT, false);
        }
    };
    let Some(key) = keys.iter().find(|key| !is_loose(key)) else { return clear() };
    let Some((plans, shape)) = plans_from(from, std::slice::from_ref(key)) else { return clear() };
    match plans.first() {
        Some((_, plan)) if shape == BundleShape::Uploaded && plan.root_count() == 1 => {
            let mut state = target.state.borrow_mut();
            plan.instantiate_root(&mut state, &target.reflection, id);
        }
        _ => clear(),
    }
}

/// A loopback client's copy `id` (of `target`) whose server instance is gone while bundles `keys` waited there (the server
/// destroyed it, or let it go): they import at the copy from the server's source `from`, the one it stands for first, as at the
/// server's ([`import`]), so the copy is whole as the game's client holds it (its leaving fires the CollectionService signals of
/// what they hold: [`before_leaving`])
pub(crate) fn import_from(from: &Engine, target: &Engine, id: InstanceId, keys: &[String]) {
    if let Some(instance) = target.state.borrow_mut().dom.get_mut(id) {
        instance.set_flag(flags::BUNDLE_ROOT, false);
    }
    let mut keys = keys.to_vec();
    crate::sort::by_key(&mut keys, |key| is_loose(key));
    let Some((plans, shape)) = plans_from(from, &keys) else { return };
    for (key, plan) in plans {
        if target.state.borrow().dom.get(id).is_none() {
            return;
        }
        install(target, id, &key, &plan, shape);
    }
}

/// The plans of bundles `keys` from `from`'s source (fetched when it does not hold them), with the source's shape: one that cannot
/// be loaded is warned of and left out; none while an import under way holds the source
fn plans_from(from: &Engine, keys: &[String]) -> Option<(Vec<(String, Arc<ModelPlan>)>, BundleShape)> {
    let (source, project, shape) = {
        let mut state = from.state.borrow_mut();
        let assets = &mut state.project.model_assets;
        (assets.source.take(), assets.project.clone(), assets.shape)
    };
    let mut source = source?;
    let mut plans = Vec::with_capacity(keys.len());
    for key in keys {
        let result = source.bundle(&project, key).and_then(|path| {
            crate::files::note(&path);
            plan_for(from, &path)
        });
        match result {
            Ok(plan) => plans.push((key.clone(), plan)),
            Err(error) => {
                crate::files::note_unchecked("a bundle failed to load");
                from.warn(format!("modelAssets {key}: {error}"));
            }
        }
    }
    from.state.borrow_mut().project.model_assets.source = Some(source);
    Some((plans, shape))
}

/// How a bundle's plan goes in at the instance it waits at.
enum Installing {
    /// Its roots as children of the instance (a [`BundleShape::Members`] file)
    Roots,
    /// Its one root is the instance, the placeholder at its path (an uploaded bundle)
    As,
    /// The children of its one root as children of the instance (a loose bundle)
    Members,
}

/// Puts bundle `key`'s plan in at `id`, the instance it waits at, as a game's installer installs it.
fn install(engine: &Engine, id: InstanceId, key: &str, plan: &Arc<ModelPlan>, shape: BundleShape) {
    let how = match shape {
        BundleShape::Members => Installing::Roots,
        BundleShape::Uploaded if plan.root_count() != 1 => {
            engine.warn(format!(
                "modelAssets {key}: the bundle holds {} instances at its top, where the game installs a bundle of one; they are mounted in a folder at its path",
                plan.root_count()
            ));
            Installing::Roots
        }
        BundleShape::Uploaded if is_loose(key) => Installing::Members,
        BundleShape::Uploaded => Installing::As,
    };
    // Imported children replace only the Studio placeholders with the same names.
    let names: FxHashSet<&[u8]> = match how {
        Installing::Roots => plan.root_names().collect(),
        Installing::As | Installing::Members => plan.first_root_child_names().collect(),
    };
    let obsolete = {
        let state = engine.state.borrow();
        state.dom.at(id).children.iter().copied().filter(|child| {
            let child = state.dom.at(*child);
            child.has(flags::STUDIO_ONLY) && names.contains(child.name.as_bytes())
        }).collect::<Vec<_>>()
    };
    // (with no event: the game installs a bundle over what the place held at its path when it starts, before any script looks,
    // and the stand-ins of that are made only when a script looks below, after the import: a script never saw them; a loopback
    // client's copies go the same way, loopback/replicate.rs copy_import)
    if !obsolete.is_empty() {
        let mut state = engine.state.borrow_mut();
        for child in obsolete {
            state.dom.detach(child);
        }
    }
    for warning in plan.warnings() {
        engine.warn(warning.clone());
    }
    // (the roots now, the rest as scripts look at it; in a world all of it, which the world's walks, its queries and the
    // recorder read whole: plan.rs make_level)
    crate::timing::time("bundles: instantiate", || {
        let mut state = engine.state.borrow_mut();
        match how {
            Installing::Roots => {
                plan.instantiate_lazy(&mut state, &engine.reflection, id);
            }
            Installing::As => plan.instantiate_lazy_as(&mut state, &engine.reflection, id),
            Installing::Members => {
                plan.instantiate_lazy_members(&mut state, &engine.reflection, id);
            }
        }
    });
}

/// A child `name` of `parent` a script looked up by name (FindFirstChild, WaitForChild, an index) and did not find, below
/// the mount: when that path is a manifest alias's, the alias is made now, once, as the game's installer makes it when a
/// client asks for the path ([`install_alias`]); a folder on the way to an alias is made as the installer makes the
/// alias's folders. What is at the path then, if anything. An alias nothing asks for is never made, and a listing does not
/// make one.
pub fn requested(engine: &Engine, parent: InstanceId, name: &[u8]) -> Option<InstanceId> {
    let ask_policy = {
        let state = engine.state.borrow();
        let assets = &state.project.model_assets;
        let root = assets.root.filter(|_| !assets.aliases.is_empty())?;
        // (a lookup that missed outside the mount allocates nothing)
        let mut at = parent;
        while at != root {
            at = state.dom.at(at).parent?;
        }
        assets.policy.is_some()
    };
    if ask_policy {
        withhold_by_policy(engine);
    }
    let alias = {
        let mut state = engine.state.borrow_mut();
        let state = &mut *state;
        let assets = &mut state.project.model_assets;
        let root = assets.root.filter(|_| !assets.aliases.is_empty())?;
        let mut path = vec![String::from_utf8_lossy(name).into_owned()];
        let mut at = parent;
        while at != root {
            let node = state.dom.at(at);
            path.push(String::from_utf8_lossy(node.name.as_bytes()).into_owned());
            at = node.parent?;
        }
        path.reverse();
        let mut wanted = path.join("/");
        match assets.aliases.remove(&wanted) {
            Some(model) => Some((wanted, model)),
            None => {
                // All aliases below this folder are contiguous. Only the first key at or
                // beyond the slash-terminated prefix can start such a range.
                wanted.push('/');
                let (key, _) = assets.aliases.range::<str, _>((std::ops::Bound::Included(wanted.as_str()), std::ops::Bound::Unbounded)).next()?;
                key.starts_with(&wanted).then_some(())?;
                None
            }
        }
    };
    match alias {
        Some((key, model)) => install_alias(engine, &key, &model),
        None => {
            folder(engine, parent, &String::from_utf8_lossy(name));
        }
    }
    engine.state.borrow().dom.find_child(parent, name)
}

/// rur.json `modelAssets.policy`: the project's Luau module that says which asset paths the game withholds, as its asset
/// installer asks it before it makes an alias. Required in the run (on each side of a loopback run, in that side's VM) when a
/// script first asks for a path at or above an alias, its `IsUnavailable(path)` is asked once for each of the manifest's
/// aliases (paths as the manifest spells them, from the mount: `Models/...`): an alias whose own path it answers truthy for,
/// or, its own path not, whose model's path (the end of its aliases) it does, is withheld (not made, nor its folders for it).
/// A module that cannot be found or required, has no `IsUnavailable` function, or raises when asked is reported, and then no
/// alias is made, as the installer that requires it fails. Without the setting every alias is made.
fn withhold_by_policy(engine: &Engine) {
    let (policy, aliases) = {
        let mut state = engine.state.borrow_mut();
        let assets = &mut state.project.model_assets;
        let Some(policy) = assets.policy.take() else { return };
        let aliases: Vec<(String, String)> = assets.aliases.iter().map(|(key, model)| (key.clone(), model.clone())).collect();
        (policy, aliases)
    };
    let withheld = match policy_verdicts(engine, &policy, &aliases) {
        Ok(withheld) => withheld,
        Err(problem) => {
            engine.warn(format!("modelAssets.policy {policy}: {problem}; no alias is made"));
            aliases.into_iter().map(|(key, _)| key).collect()
        }
    };
    let mut state = engine.state.borrow_mut();
    for key in withheld {
        state.project.model_assets.aliases.remove(&key);
    }
}

/// The aliases (key, model) that policy module `policy` withholds ([`withhold_by_policy`]), or why it could not say
fn policy_verdicts(engine: &Engine, policy: &str, aliases: &[(String, String)]) -> Result<Vec<String>, String> {
    let lua = crate::lua::raw::engine_lua(engine).ok_or("the run's Luau is not running")?;
    let mut segments = policy.split('.');
    let service = segments.next().unwrap_or_default();
    let mut module = services::find_service(engine, engine.world().game, service).ok_or_else(|| format!("no service {service}"))?;
    for name in segments {
        module = child_of(engine, module, name).ok_or_else(|| format!("no {name} in {}", engine.state.borrow().dom.full_name(&engine.reflection, module)))?;
    }
    let class = engine.state.borrow().dom.at(module).class;
    if !engine.reflection.is_a(class, "ModuleScript") {
        return Err(format!("a {}, not a ModuleScript", engine.reflection.class(class).name));
    }
    let failed = |error: mlua::Error| crate::scheduler::error_message(&error);
    let exports = crate::lua::modules::require(&lua, engine, module).map_err(|error| format!("requiring it failed: {}", failed(error)))?;
    let ask = match &exports {
        mlua::Value::Table(table) => table.get::<mlua::Value>("IsUnavailable").ok(),
        _ => None,
    };
    let Some(mlua::Value::Function(ask)) = ask else { return Err("it returns no IsUnavailable function".into()) };
    let unavailable = |path: &str| -> Result<bool, String> {
        let answer = ask.call::<mlua::Value>(path).map_err(|error| format!("IsUnavailable(\"{path}\") raised: {}", failed(error)))?;
        Ok(!matches!(answer, mlua::Value::Nil | mlua::Value::Boolean(false)))
    };
    let mut withheld = Vec::new();
    for (key, model) in aliases {
        // (the installer: a withheld path first, then the path its aliases end at)
        if unavailable(key)? || unavailable(model)? {
            withheld.push(key.clone());
        }
    }
    Ok(withheld)
}

/// Alias `key` of the model at path `model`, as the game's installer makes one: a copy of that model (its bundle imported
/// first), named as the key's last segment, in the key's folders (made where missing); none when the key's path holds an
/// instance already.
fn install_alias(engine: &Engine, key: &str, model: &str) {
    let Some(root) = engine.state.borrow().project.model_assets.root else { return };
    let Some(found) = model.split('/').try_fold(root, |at, name| child_of(engine, at, name)) else {
        engine.warn(format!("modelAssets {key}: its AliasOf {model} is not among the bundles"));
        return;
    };
    let class = engine.state.borrow().dom.at(found).class;
    if !engine.reflection.class_id("Model").is_some_and(|wanted| engine.reflection.class(class).is_a(wanted)) {
        engine.warn(format!("modelAssets {key}: its AliasOf {model} is a {}, and an alias copies a Model", engine.reflection.class(class).name));
        return;
    }
    let names: Vec<&str> = key.split('/').collect();
    let (name, folders) = names.split_last().expect("a key has a segment");
    let parent = folders.iter().fold(root, |at, folder_name| child_of(engine, at, folder_name).unwrap_or_else(|| folder(engine, at, folder_name)));
    if child_of(engine, parent, name).is_some() {
        return;
    }
    super::materialize_deep(engine, found);
    let copy = {
        let mut state = engine.state.borrow_mut();
        let copy = core::clone_instance(&mut state, &engine.reflection, found);
        if let Some(copy) = copy {
            core::raw_set_silent(&mut state, &engine.reflection, copy, K::Name as NameId, Value::String(Str::from(*name)));
            state.dom.attach(copy, parent);
            // (made in place as the bundles are: its joints are indexed as theirs are)
            for node in std::iter::once(copy).chain(state.dom.descendants(copy)) {
                crate::world::joints::made_in_place(&mut state, &engine.reflection, node);
            }
        }
        copy
    };
    match copy {
        Some(_) => {
            let after = engine.state.borrow().dom.at(parent).children.len();
            made_here(engine, parent, after.saturating_sub(1));
        }
        None => engine.warn(format!("modelAssets {key}: its AliasOf {model} is not Archivable")),
    }
}

/// The child `name` of `at` as a script finds it: what waits there imported first, and a bundle's placeholder made the
/// bundle's instance.
fn child_of(engine: &Engine, at: InstanceId, name: &str) -> Option<InstanceId> {
    crate::lua::instance::materialize(engine, at);
    let child = engine.state.borrow().dom.find_child(at, name.as_bytes())?;
    if engine.state.borrow().dom.at(child).has(flags::BUNDLE_ROOT) {
        reveal(engine, child);
    }
    Some(child)
}

/// Remembers the bundles this engine imported, for the next mount of the same bundles to decode
/// ahead (a guess: a bundle imported differently is fetched and decoded as usual): the mount's list
/// (what `ree serve --warm` and a scene's first run read) and the scene's, which an empty list
/// replaces too (a scene that imports nothing then decodes nothing ahead: a profile's scenes ran one
/// after another, and each decoded the last one's bundles, 470 MB in a lobby after the mesh effects).
pub fn remember(engine: &Engine) {
    let state = engine.state.borrow();
    let assets = &state.project.model_assets;
    if let Some(index) = &assets.tags {
        index.save();
    }
    let mut seen = FxHashSet::default();
    let keys: Vec<&str> = assets.imported.iter().map(String::as_str).filter(|key| seen.insert(*key)).collect();
    if let Some((path, previous)) = &assets.recent {
        if !keys.is_empty() && !keys.iter().copied().eq(previous.iter().map(String::as_str)) {
            let _ = crate::files::write_atomic(path, keys.join("\n").as_bytes());
        }
    }
    if let Some((path, previous)) = &assets.scene {
        if !previous.as_ref().is_some_and(|previous| keys.iter().copied().eq(previous.iter().map(String::as_str))) {
            let _ = crate::files::write_atomic(path, keys.join("\n").as_bytes());
        }
    }
}

/// Stops the engine's bundle source (the asset worker) ahead of a process exit that skips the
/// engine's teardown.
pub fn stop(engine: &Engine) {
    let source = engine.state.borrow_mut().project.model_assets.source.take();
    drop(source);
}

/// The mount's list of the bundles its last run imported and the scene's (each with where it is kept;
/// the scene's is None when it has not run).
#[allow(clippy::type_complexity)]
fn recent_lists(repo: &Path, project: &Path, mount: &str, prefixes: &[String], scene: Option<&str>) -> (Option<(PathBuf, Vec<String>)>, Option<(PathBuf, Option<Vec<String>>)>) {
    let read = |path: &Path| std::fs::read_to_string(path).ok().map(|text| text.lines().filter(|line| !line.is_empty()).map(str::to_string).collect::<Vec<String>>());
    let recent = recent_file(repo, project, mount, prefixes, None).map(|path| {
        let keys = read(&path).unwrap_or_default();
        (path, keys)
    });
    let scene = scene.and_then(|scene| recent_file(repo, project, mount, prefixes, Some(scene))).map(|path| {
        let keys = read(&path);
        (path, keys)
    });
    (recent, scene)
}

/// The bundles to decode ahead: the scene's last run's imports, or, on its first run, the mount's last run's.
fn ahead<'a>(recent: &'a Option<(PathBuf, Vec<String>)>, scene: &'a Option<(PathBuf, Option<Vec<String>>)>) -> Option<&'a Vec<String>> {
    match scene {
        Some((_, Some(keys))) => Some(keys),
        _ => recent.as_ref().map(|(_, keys)| keys),
    }
}

/// `<state dir>/model-bundles/recent-<digest of the project folder, mount and prefixes>.txt`, or with a scene
/// ([`ModelAssetsOverride::scene`]) `recent-<digest of those and the scene>.txt`
fn recent_file(repo: &Path, project: &Path, mount: &str, prefixes: &[String], scene: Option<&str>) -> Option<PathBuf> {
    use sha2::{Digest, Sha256};
    let directory = crate::state_dir(repo).join("model-bundles");
    std::fs::create_dir_all(&directory).ok()?;
    let name = match scene {
        Some(scene) => serde_json::to_string(&json!([project, mount, prefixes, scene])).ok()?,
        None => serde_json::to_string(&json!([project, mount, prefixes])).ok()?,
    };
    let digest: String = Sha256::digest(name.as_bytes()).iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    Some(directory.join(format!("recent-{digest}.txt")))
}

type Stamp = crate::files::Stamp;

fn file_stamp(path: &Path) -> Option<Stamp> {
    crate::files::stamp(path)
}

/// Converted bundles kept between engines, by file (its size and modification time unchanged): one
/// store a service's workers share, so a bundle is converted once for all of them.
pub type BundleStore = Arc<Mutex<FxHashMap<PathBuf, (Stamp, Arc<ModelPlan>)>>>;

thread_local! {
    /// The store of a thread that runs many engines ([`keep_bundles`], [`keep_bundles_in`])
    static KEPT: RefCell<Option<BundleStore>> = const { RefCell::new(None) };
}

/// For a thread that runs many engines one after another (a `ree serve` worker): bundle files
/// stay converted between its engines ([`ModelPlan`]), so a bundle file is decoded and converted
/// once while it is unchanged, and each engine only makes its instances.
pub fn keep_bundles() {
    KEPT.with(|kept| {
        kept.borrow_mut().get_or_insert_with(|| crate::alloc::long_lived(BundleStore::default));
    });
}

/// [`keep_bundles`] with `store`, which other threads keep their bundles in too (a service's workers).
pub fn keep_bundles_in(store: BundleStore) {
    KEPT.with(|kept| *kept.borrow_mut() = Some(store));
}

fn store() -> Option<BundleStore> {
    KEPT.with(|kept| kept.borrow().clone())
}

/// Drops the kept plans of bundle files that changed or are gone (a manifest pinning a new version
/// replaces a bundle's file: the old version's plan would be kept for nothing while the service lives).
pub fn forget_stale_bundles() {
    if let Some(store) = store() {
        if let Ok(mut kept) = store.lock() {
            kept.retain(|path, (stamp, _)| file_stamp(path) == Some(*stamp));
        }
    }
}

fn kept_plan(path: &Path) -> Option<Arc<ModelPlan>> {
    let stamp = file_stamp(path)?;
    let store = store()?;
    let kept = store.lock().ok()?;
    let (kept_stamp, plan) = kept.get(path)?;
    (*kept_stamp == stamp).then(|| plan.clone())
}

/// A converted bundle file, kept when the thread keeps bundles.
fn keep(path: &Path, plan: Arc<ModelPlan>) -> Arc<ModelPlan> {
    if let (Some(stamp), Some(store)) = (file_stamp(path), store()) {
        if let Ok(mut kept) = store.lock() {
            crate::alloc::long_lived(|| kept.insert(path.to_path_buf(), (stamp, plan.clone())));
        }
    }
    plan
}

/// Whether this thread keeps converted bundles ([`keep_bundles`]).
fn kept_plans() -> bool {
    KEPT.with(|kept| kept.borrow().is_some())
}

/// A bundle file converted: kept, else read from its converted file, else read, decoded and
/// converted now.
fn plan_for(engine: &Engine, path: &Path) -> Result<Arc<ModelPlan>, String> {
    if let Some(plan) = kept_plan(path) {
        crate::profiler::caches::hit(crate::profiler::caches::Cache::BundlePlans);
        return Ok(plan);
    }
    let (plan, notes) = crate::timing::time("bundles: convert", || convert_file(&engine.reflection, path))?;
    Ok(kept_unless_noted(engine, path, plan, &notes))
}

/// A bundle file's plan just converted, kept when the thread keeps bundles, unless reading the file noted something
/// (project::decode_model): that is warned about, and the file converted again next time, so each run reports it.
fn kept_unless_noted(engine: &Engine, path: &Path, plan: ModelPlan, notes: &[String]) -> Arc<ModelPlan> {
    // (a plan kept across runs is copied to this thread's long-lived heap: crate::alloc)
    let plan = Arc::new(if kept_plans() { crate::alloc::long_lived(|| plan.compacted()) } else { plan });
    if notes.is_empty() {
        return keep(path, plan);
    }
    super::warn_notes(engine, &path.to_string_lossy(), notes);
    plan
}

/// Bundle file `path` converted: read from the converted file beside it (`<file>.plan`) when this
/// build wrote it for the file as it is, else read, decoded and converted now, and written there
/// for the next run (a one-shot recording decoded and converted its ~100 bundles on 8 threads
/// each time: 2 s of CPU in a quarter of a second, and the decoded files' memory). With what reading
/// the file noted (project::decode_model); a file that noted something is not written there, so the
/// next run reads it again and reports it too.
fn convert_file(reflection: &Reflection, path: &Path) -> Converted {
    let cache = converted_path(path);
    let key = converted_key(path);
    if let Some(plan) = key.as_ref().and_then(|key| read_plan(&cache, key)) {
        crate::profiler::caches::hit(crate::profiler::caches::Cache::BundlePlans);
        return Ok((plan, Vec::new()));
    }
    crate::profiler::caches::miss(crate::profiler::caches::Cache::BundlePlans);
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let (mut dom, notes) = decode_model(&bytes)?;
    drop(bytes);
    // (the server loads a bundle and sends it: its rotations as a client receives them)
    super::received::as_received(&mut dom);
    let plan = ModelPlan::new(reflection, &dom, dom.root().children());
    drop(dom);
    if let (Some(key), true) = (&key, notes.is_empty()) {
        if let Some(encoded) = plan.encode(key) {
            write_atomic(&cache, &encoded);
            drop(encoded);
            // (read back in place: the plan's pages become the file's)
            if let Some(mapped) = Mapping::open(&cache).and_then(|file| ModelPlan::decode_mapped(file, key)) {
                return Ok((mapped, notes));
            }
        }
    }
    Ok((plan, notes))
}

/// The plan in converted file `cache` when it was written for `key`: mapped and read in place where
/// the system allows (its pages are the file's, shared by every run reading it), else read.
fn read_plan(cache: &Path, key: &[u8]) -> Option<ModelPlan> {
    match Mapping::open(cache) {
        Some(file) => ModelPlan::decode_mapped(file, key),
        None => ModelPlan::decode(&std::fs::read(cache).ok()?, key),
    }
}

/// Where bundle file `path`'s converted plan is kept.
fn converted_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".plan");
    PathBuf::from(name)
}

/// Isolated in its own leaf module so changing `OUT_DIR/conversion_digest.rs` only dirties one
/// tiny codegen unit instead of propagating through `model_assets` via ThinLTO.
mod conversion_digest {
    const DIGEST: &str = include!(concat!(env!("OUT_DIR"), "/conversion_digest.rs"));

    #[inline(never)]
    pub(super) fn get() -> &'static str {
        std::hint::black_box(DIGEST)
    }
}

/// What a converted file must have been written for: the conversion (build.rs digests its code,
/// the reflection and the dump it resolves names and classes with, and the decoders' versions: a
/// rebuild that changed none of them keeps every plan) and the bundle file as it is.
fn converted_key(path: &Path) -> Option<Vec<u8>> {
    let stamp = file_stamp(path)?;
    Some(format!("conversion {}|{}|{}", conversion_digest::get(), stamp.len, stamp.modified).into_bytes())
}

/// Bundle files decoded and converted on other threads, taken by the imports that need them (the
/// decoded instances, several times the size of their plan, never wait for the importing thread).
pub struct Decoding {
    state: Mutex<DecodingState>,
    ready: Condvar,
}

#[derive(Default)]
struct DecodingState {
    queue: VecDeque<String>,
    slots: FxHashMap<String, Slot>,
}

/// A bundle file's plan and what reading the file noted ([`convert_file`])
type Converted = Result<(ModelPlan, Vec<String>), String>;

enum Slot {
    Queued(PathBuf),
    Running,
    Ready(PathBuf, Converted),
}

impl Decoding {
    /// Decodes and converts `files` (key, model file) in their order on up to 8 threads; None when
    /// there are none.
    fn start(files: Vec<(String, PathBuf)>, reflection: Arc<Reflection>) -> Option<Arc<Decoding>> {
        if files.is_empty() {
            return None;
        }
        let threads = std::thread::available_parallelism().map(|n| n.get() / 2).unwrap_or(4).clamp(1, 8).min(files.len());
        let mut state = DecodingState::default();
        for (key, path) in files {
            state.queue.push_back(key.clone());
            state.slots.insert(key, Slot::Queued(path));
        }
        let decoding = Arc::new(Decoding { state: Mutex::new(state), ready: Condvar::new() });
        for _ in 0..threads {
            let shared = decoding.clone();
            let reflection = reflection.clone();
            let _ = std::thread::Builder::new().name("ree-bundles".into()).spawn(move || shared.work(&reflection));
        }
        Some(decoding)
    }

    fn work(&self, reflection: &Reflection) {
        loop {
            let (key, path) = {
                let Ok(mut state) = self.state.lock() else { return };
                let Some(key) = state.queue.pop_front() else { return };
                match state.slots.get_mut(&key) {
                    Some(slot @ Slot::Queued(_)) => match std::mem::replace(slot, Slot::Running) {
                        Slot::Queued(path) => (key, path),
                        _ => unreachable!(),
                    },
                    _ => continue,
                }
            };
            let result = convert_file(reflection, &path);
            let Ok(mut state) = self.state.lock() else { return };
            state.slots.insert(key, Slot::Ready(path, result));
            self.ready.notify_all();
        }
    }

    /// Bundle `key`'s file and its decoding: waits while it is being decoded; None when it was
    /// never queued or no thread took it yet (the caller decodes it then).
    fn take(&self, key: &str) -> Option<(PathBuf, Converted)> {
        let mut state = self.state.lock().ok()?;
        loop {
            match state.slots.get(key)? {
                Slot::Queued(_) => {
                    state.slots.remove(key);
                    return None;
                }
                Slot::Running => state = self.ready.wait(state).ok()?,
                Slot::Ready(..) => match state.slots.remove(key) {
                    Some(Slot::Ready(path, result)) => return Some((path, result)),
                    _ => return None,
                },
            }
        }
    }
}

/// An asset worker: a child process that answers one JSON request a line on its stdin with one JSON
/// reply a line on its stdout (`{"command":"catalog", ...}`: the manifest's bundle keys as `bundles`;
/// `{"command":"asset","uri":"rbxassetid://<id>?version=<v>","out":<file>}`: the asset downloaded into
/// `out`, its path as `file`; a reply with `error` is a failure), and handles any authentication the
/// downloads need itself. ree passes it nothing but the requests and `--offline`.
/// Its executable is `REE_ASSET_WORKER`.
/// A bundle file is
/// the asset version the manifest pins, as uploaded (the worker's `asset` command:
/// [`BundleShape::Uploaded`]; its `bundle` command writes only the children of the bundle's
/// instance), at `<state dir>/model-bundles/asset-<AssetId>-v<Version>.rbxm`: named by what it holds,
/// so a file that exists is current and one file serves every project folder that pins the version.
/// The files the `bundle` command wrote here before (`<sha256 of [project folder, key]>-<manifest line
/// digest>.rbxm`, the name roblox-ui-renderer's asset helper gives its own, and their plans) are never
/// read; each goes when its bundle is next used. Started on first use: the catalog and the bundle
/// files are reused while the manifest pins the same versions.
pub struct AssetWorker {
    repo: PathBuf,
    offline: bool,
    worker: Option<Worker>,
    manifest: Option<Manifest>,
    directory: Option<PathBuf>,
}

struct Worker {
    child: Child,
    input: ChildStdin,
    replies: Receiver<String>,
    /// The folder a standalone worker runs in (the state dir). `None` for a host's worker, which keeps the folder it had.
    working_directory: Option<PathBuf>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How long one request may take (a first bundle download included).
const WORKER_TIMEOUT: Duration = Duration::from_secs(90);

/// `path` made absolute from the current directory. The worker runs in the state dir, where a relative path would name
/// another file.
pub(crate) fn absolute_path(path: &Path) -> Result<PathBuf, String> {
    std::path::absolute(path).map_err(|error| error.to_string())
}

/// A worker path with a directory, made absolute from the client's current folder. A bare name is resolved here on
/// Windows only.
///
/// Windows: a service runs a copy of ree from the state dir. If it were handed the bare name, `Command` would search
/// beside that copy first, and a worker file in the state dir could replace the client's choice. So the client searches
/// once and forwards an absolute path, or the lookup failure.
///
/// Unix: the bare name stays, for `Command`'s own search and permission checks (a file the caller cannot execute is
/// skipped). That search never looks beside the executable, and it reads the absolute PATH the client resolved
/// ([`crate::launch::path_variables`]), so it gives the same answer from the state dir.
pub(crate) fn resolve_executable(executable: &Path) -> Result<PathBuf, String> {
    let is_bare_name = executable.components().count() == 1 && !executable.is_absolute();
    if !is_bare_name {
        return absolute_path(executable);
    }
    #[cfg(windows)]
    {
        resolve_windows_executable(executable)
    }
    #[cfg(not(windows))]
    {
        Ok(executable.to_path_buf())
    }
}

/// Finds a bare worker name the way `Command` does on Windows, but from the client: the first of the search folders
/// ([`windows_search_directories`]) that holds the file.
#[cfg(windows)]
fn resolve_windows_executable(name: &Path) -> Result<PathBuf, String> {
    // Command appends .exe only when the bare name has no dot
    let has_extension = name.as_os_str().as_encoded_bytes().contains(&b'.');
    for directory in windows_search_directories()? {
        let mut file = directory.join(name);
        if !has_extension {
            file.set_extension("exe");
        }
        // Like Command's GetFileAttributesW check, a directory or link counts as found, and spawn diagnoses it.
        if std::fs::symlink_metadata(&file).is_ok() {
            return Ok(file);
        }
    }
    Err(format!("asset worker {}: program not found", name.display()))
}

/// The folders `Command` searches on Windows, in its order: the folder of the running executable, the system folder,
/// the Windows folder, then each PATH entry made absolute. Empty PATH entries are skipped, and the current folder is
/// never searched, so a file in the project cannot stand in for the worker.
#[cfg(windows)]
fn windows_search_directories() -> Result<Vec<PathBuf>, String> {
    unsafe extern "system" {
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
        fn GetWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }
    let mut directories = Vec::new();
    let client = std::env::current_exe().map_err(|error| error.to_string())?;
    if let Some(directory) = client.parent() {
        directories.push(directory.to_path_buf());
    }
    for get_directory in [GetSystemDirectoryW, GetWindowsDirectoryW] {
        if let Some(directory) = windows_directory(get_directory) {
            directories.push(directory);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&paths).filter(|directory| !directory.as_os_str().is_empty()) {
            directories.push(absolute_path(&directory)?);
        }
    }
    Ok(directories)
}

/// A Windows folder from `GetSystemDirectoryW` or `GetWindowsDirectoryW`, which return the length written, or the
/// length needed (the terminating NUL included) when the buffer is too small. `None` when the call fails.
#[cfg(windows)]
fn windows_directory(get_directory: unsafe extern "system" fn(*mut u16, u32) -> u32) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let mut buffer = vec![0u16; 260];
    loop {
        // SAFETY: the OS writes at most the supplied capacity; a larger return asks for a larger buffer.
        let length = unsafe { get_directory(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if length == 0 {
            return None;
        }
        if length < buffer.len() {
            return Some(PathBuf::from(OsString::from_wide(&buffer[..length])));
        }
        buffer.resize(length + 1, 0);
    }
}

/// The environment variables that carry the client's worker choice or lookup failure to a standalone service.
/// Windows always forwards an absolute path or a failure; Unix keeps bare names and uses the client's absolute PATH.
/// A host keeps its own worker lookup.
pub(crate) fn worker_variables() -> Vec<(&'static str, OsString)> {
    // each worker variable with the one that carries its lookup failure
    let workers = [
        ("REE_ASSET_WORKER", "REE_ASSET_WORKER_ERROR"),
    ];
    let mut variables = Vec::new();
    for (name, error_name) in workers {
        let is_named = std::env::var_os(name).is_some_and(|value| !value.is_empty());
        if !is_named {
            continue;
        }
        // a failure already in the environment is passed on as it is
        if let Some(error) = std::env::var_os(error_name) {
            variables.push((error_name, error));
            continue;
        }
        // REE_ASSET_WORKER is the only worker, and standalone_worker is its lookup
        match standalone_worker() {
            Ok(executable) => variables.push((name, executable.into_os_string())),
            Err(error) => variables.push((error_name, error.into())),
        }
    }
    variables
}

/// What a run reports when no worker is named and there is no checkout to look beside (a standalone run, or the public
/// build). In standalone mode, explains why ree chose standalone mode (which executable path(s) lacked a checkout) and
/// how to configure a worker or run from a checkout.
fn worker_not_named() -> String {
    format_worker_not_named(crate::standalone_sources())
}

fn format_worker_not_named(standalone_sources: Option<&[PathBuf]>) -> String {
    match standalone_sources {
        Some(sources) => {
            let why = if sources.is_empty() {
                "no roblox-engine-emulator Cargo.toml + Cargo.lock ancestor found".to_string()
            } else {
                let checked = sources.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join(", ");
                format!("no roblox-engine-emulator Cargo.toml + Cargo.lock ancestor above {checked}")
            };
            format!(
                "manifest bundles need an asset worker: running in standalone mode ({why}); set REE_ASSET_WORKER to the worker executable (and REE_ASSET_WORKER_ARGS for any arguments, using absolute paths because standalone workers run in the state dir), or run a build inside a roblox-engine-emulator checkout (docs/engine.md, \"Asset bundles\")"
            )
        }
        None => "manifest bundles need an asset worker: set REE_ASSET_WORKER to the worker executable (and REE_ASSET_WORKER_ARGS for any arguments) (docs/engine.md, \"Asset bundles\")".to_string(),
    }
}

/// Splits `REE_ASSET_WORKER_ARGS` into argv tokens: whitespace-separated, with `'...'` verbatim single
/// quotes and `"..."` double quotes following Windows command-line backslash rules (backslashes are
/// literal except runs immediately preceding `"`, where `2n` backslashes emit `n` backslashes and close
/// the quote while `2n+1` emit `n` backslashes and a literal `"`).
fn parse_worker_args(raw: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_whitespace() {
            if in_token {
                args.push(std::mem::take(&mut current));
                in_token = false;
            }
            continue;
        }
        in_token = true;
        match ch {
            '\'' => loop {
                match chars.next() {
                    Some('\'') => break,
                    Some(c) => current.push(c),
                    None => return Err("REE_ASSET_WORKER_ARGS: unclosed ' quote".to_string()),
                }
            },
            '"' => loop {
                match chars.next() {
                    Some('"') => break,
                    Some('\\') => {
                        let mut slashes = 1usize;
                        while chars.peek() == Some(&'\\') {
                            chars.next();
                            slashes += 1;
                        }
                        if chars.peek() == Some(&'"') {
                            for _ in 0..(slashes / 2) {
                                current.push('\\');
                            }
                            chars.next();
                            if slashes % 2 == 1 {
                                current.push('"');
                            } else {
                                break;
                            }
                        } else {
                            for _ in 0..slashes {
                                current.push('\\');
                            }
                        }
                    }
                    Some(c) => current.push(c),
                    None => {
                        return Err(
                            "REE_ASSET_WORKER_ARGS: unclosed \" quote (use single quotes '...' for paths with a trailing backslash, or double the trailing backslash before \")"
                                .to_string(),
                        );
                    }
                }
            },
            other => current.push(other),
        }
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}


/// An explicitly named worker, or the lookup failure the client sent along with it. `None` when `name` is not set.
fn named_worker(name: &str) -> Option<Result<PathBuf, String>> {
    let value = std::env::var_os(name).filter(|value| !value.is_empty())?;
    Some(match std::env::var(format!("{name}_ERROR")) {
        Ok(error) => Err(error),
        Err(_) => Ok(PathBuf::from(value)),
    })
}

/// The named standalone worker, resolved by [`resolve_executable`], or the lookup failure passed by the client.
fn standalone_worker() -> Result<PathBuf, String> {
    // Looked up once, so every start and every forwarded variable agrees with the first answer, which is the client's
    // (a service or worker may later run from another executable folder or working folder).
    static WORKER: std::sync::OnceLock<Result<PathBuf, String>> = std::sync::OnceLock::new();
    WORKER.get_or_init(resolve_named_worker).clone()
}

fn resolve_named_worker() -> Result<PathBuf, String> {
    let named = named_worker("REE_ASSET_WORKER").unwrap_or_else(|| Err(worker_not_named()));
    named.and_then(|executable| resolve_executable(&executable))
}

/// The worker's failures, as warnings and errors name them
const WORKER_TIMED_OUT: &str = "the asset worker's request timed out";
const WORKER_EXITED: &str = "the asset worker exited";
const WORKER_ERROR: &str = "asset worker";
const WORKER_NO_MODEL: &str = "the asset worker returned no model file";
const WORKER_NO_ASSET: &str = "the asset worker returned no asset file";
const NOT_IN_MANIFEST: &str = "the asset manifest has no line of its own with";

impl AssetWorker {
    pub fn new(repo: &Path, offline: bool) -> Self {
        Self { repo: repo.to_path_buf(), offline, worker: None, manifest: None, directory: None }
    }

    /// The executable this source runs. A standalone run names its worker and may carry the client's lookup failure; a
    /// host or a binary in a checkout looks for it exactly as before standalone binaries.
    pub fn executable(_repo: &Path) -> Result<PathBuf, String> {
        if crate::is_standalone(_repo) {
            return standalone_worker();
        }
        // host mode keeps the lookup it had before standalone binaries
        std::env::var_os("REE_ASSET_WORKER")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(worker_not_named)
    }

    fn worker_args(executable: &Path, standalone: bool) -> Result<Vec<String>, String> {
        let _ = standalone;
        if let Some(raw) = std::env::var_os("REE_ASSET_WORKER_ARGS").filter(|v| !v.is_empty()) {
            let text = raw.into_string().map_err(|_| "REE_ASSET_WORKER_ARGS is not valid UTF-8".to_string())?;
            let args = parse_worker_args(&text)?;
            if !args.is_empty() {
                return Ok(args);
            }
        }
        let _ = executable;
        Ok(Vec::new())
    }

    fn start(&self) -> Result<Worker, String> {
        let standalone = crate::is_standalone(&self.repo);
        let executable = Self::executable(&self.repo)?;
        let args = Self::worker_args(&executable, standalone)?;
        let mut command = Command::new(&executable);
        command.args(&args);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut working_directory = None;
        if standalone {
            // the worker keeps its caches in the same state dir as this process
            let state = std::path::absolute(crate::state_dir(&self.repo)).map_err(|error| error.to_string())?;
            std::fs::create_dir_all(&state).map_err(|error| error.to_string())?;
            // the same environment a service is keyed and started with, so a direct and a served worker see one
            command.env_clear().envs(crate::launch::worker_environment());
            command.current_dir(&state).env("RUR_STATE_DIR", &state);
            // a relative spelling of the worker would lead elsewhere from the state dir
            command.env("REE_ASSET_WORKER", &executable);
            working_directory = Some(state);
        }
        if self.offline {
            command.arg("--offline");
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        let mut child = command.spawn().map_err(|error| format!("starting the asset worker: {error}"))?;
        let input = child.stdin.take().ok_or("the asset worker has no stdin")?;
        let output = child.stdout.take().ok_or("the asset worker has no stdout")?;
        let (send, replies) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Worker { child, input, replies, working_directory })
    }

    fn request(&mut self, request: serde_json::Value) -> Result<serde_json::Value, String> {
        if self.worker.is_none() {
            self.worker = Some(self.start()?);
        }
        let worker = self.worker.as_mut().expect("started");
        let sent = writeln!(worker.input, "{request}").and_then(|()| worker.input.flush());
        let reply = match sent {
            Ok(()) => match worker.replies.recv_timeout(WORKER_TIMEOUT) {
                Ok(line) => serde_json::from_str::<serde_json::Value>(&line).map_err(|error| error.to_string()),
                Err(RecvTimeoutError::Timeout) => Err(WORKER_TIMED_OUT.into()),
                Err(RecvTimeoutError::Disconnected) => Err(WORKER_EXITED.into()),
            },
            Err(error) => Err(format!("{WORKER_ERROR}: {error}")),
        };
        match reply {
            Ok(reply) if reply["error"].is_string() => Err(reply["error"].as_str().unwrap_or_default().to_string()),
            Ok(reply) => Ok(reply),
            Err(error) => {
                self.worker = None;
                Err(error)
            }
        }
    }

    /// The file a worker's `asset` reply names, or `missing` when the reply has none. Only a standalone worker has a
    /// working directory (the state dir), and a relative file in its reply is a path inside it. Joining an absolute file
    /// leaves it as it is. A host's worker has no such directory, so its reply is returned unchanged, as before
    /// standalone binaries.
    fn reply_file(&self, reply: &serde_json::Value, missing: &str) -> Result<PathBuf, String> {
        let file = reply["file"].as_str().map(PathBuf::from).ok_or_else(|| missing.to_string())?;
        let working_directory = self.worker.as_ref().and_then(|worker| worker.working_directory.as_ref());
        match working_directory {
            Some(directory) => Ok(directory.join(file)),
            None => Ok(file),
        }
    }
}

impl BundleSource for AssetWorker {
    /// The catalog of the manifest as it is: kept beside the bundle files
    /// (`catalog-<digest of the project folder>.json`, with the manifest's digest), so the worker starts only when the
    /// manifest changed.
    fn catalog(&mut self, project: &Path) -> Result<Vec<String>, String> {
        let manifest = self.manifest(project)?.digest.clone();
        let file = self.directory()?.join(format!("catalog-{}.json", short_digest(&serde_json::to_string(&json!([project])).unwrap_or_default())));
        if let Some(cached) = std::fs::read(&file).ok().and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok()) {
            if cached["manifest"].as_str() == Some(manifest.as_str()) {
                if let Some(bundles) = cached["bundles"].as_array() {
                    return Ok(bundles.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
                }
            }
        }
        // The cache file above is keyed by the project as the caller spelled it; only the request to the worker changes
        let project = self.worker_path(project)?;
        let reply = self.request(json!({ "command": "catalog", "project": project, "manifest": project.join(MANIFEST) }))?;
        let bundles: Vec<String> = reply["bundles"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
        write_atomic(&file, json!({ "manifest": manifest, "bundles": bundles }).to_string().as_bytes());
        Ok(bundles)
    }

    fn bundle(&mut self, project: &Path, key: &str) -> Result<PathBuf, String> {
        let file = self.bundle_file(project, key)?;
        let out = self.worker_path(&file)?;
        self.forget_members_file(project, key);
        if crate::files::is_file(&out) {
            return Ok(out);
        }
        let uri = self.manifest(project)?.uri(key).ok_or_else(|| format!("{NOT_IN_MANIFEST} {key}'s AssetId"))?;
        let reply = self.request(json!({ "command": "asset", "uri": uri, "out": out }))?;
        let reported = self.reply_file(&reply, WORKER_NO_MODEL)?;
        if !crate::is_standalone(&self.repo) {
            // a host's worker names the file it wants imported, as before standalone binaries
            return Ok(reported);
        }
        // Converting a bundle writes its plan beside the model it imports. A worker may report a cache file of its
        // own, which is not an output the user named, so a standalone import reads the requested path in the state dir
        // and the plan lands there too. A worker that did not write that path gets a copy of what it reported.
        let wrote_requested_output = crate::files::is_file(&out);
        if reported != out && !wrote_requested_output {
            std::fs::copy(&reported, &out).map_err(|error| format!("{}: {error}", out.display()))?;
        }
        Ok(out)
    }

    fn cached(&mut self, project: &Path, key: &str) -> Option<PathBuf> {
        self.bundle_file(project, key).ok().filter(|file| crate::files::is_file(file))
    }

    fn shape(&self) -> BundleShape {
        BundleShape::Uploaded
    }

    fn expected(&mut self, project: &Path, key: &str) -> Option<PathBuf> {
        self.bundle_file(project, key).ok()
    }

    /// Offline, this worker copies what its cache holds, one after another (a miss answers at once); online, up to
    /// [`FETCHERS`] workers of their own download at once.
    fn fetch_many(&mut self, project: &Path, keys: &[String]) -> Vec<Result<PathBuf, String>> {
        if self.offline || keys.len() < 2 {
            return keys.iter().map(|key| self.bundle(project, key)).collect();
        }
        let (repo, offline) = (self.repo.clone(), self.offline);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let results: Vec<Mutex<Option<Result<PathBuf, String>>>> = keys.iter().map(|_| Mutex::new(None)).collect();
        std::thread::scope(|scope| {
            for _ in 0..FETCHERS.min(keys.len()) {
                scope.spawn(|| {
                    let mut worker = AssetWorker::new(&repo, offline);
                    loop {
                        let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(key) = keys.get(index) else { break };
                        let result = worker.bundle(project, key);
                        if let Ok(mut slot) = results[index].lock() {
                            *slot = Some(result);
                        }
                    }
                });
            }
        });
        results.into_iter().map(|slot| slot.into_inner().ok().flatten().unwrap_or_else(|| Err("not fetched".into()))).collect()
    }
}

impl AssetWorker {
    /// Downloads asset `uri` (`rbxassetid://N`, or `rbxassetid://N?version=V` for a pinned version: made of
    /// the numbers alone, crate::content_id::AssetRef::worker_uri) into file `out` through the worker (its
    /// `asset` command): the KeyframeSequences AnimationTracks play, images and meshes.
    pub fn fetch_asset(&mut self, uri: &str, out: &Path) -> Result<PathBuf, String> {
        let out = self.worker_path(out)?;
        let reply = self.request(json!({ "command": "asset", "uri": uri, "out": out }))?;
        self.reply_file(&reply, WORKER_NO_ASSET)
    }

    /// `path` as the worker should be told it. A standalone worker runs in the state dir, where a relative path would
    /// name another file, so it gets an absolute one. A host's worker is not moved, so a host's paths stay as passed
    /// (a host may also key caches by them).
    fn worker_path(&self, path: &Path) -> Result<PathBuf, String> {
        if crate::is_standalone(&self.repo) { absolute_path(path) } else { Ok(path.to_path_buf()) }
    }

    fn directory(&mut self) -> Result<PathBuf, String> {
        if let Some(directory) = &self.directory {
            return Ok(directory.clone());
        }
        let directory = crate::state_dir(&self.repo).join("model-bundles");
        std::fs::create_dir_all(&directory).map_err(|error| format!("{}: {error}", directory.display()))?;
        self.directory = Some(directory.clone());
        Ok(directory)
    }

    /// `<state dir>/model-bundles/asset-<AssetId>-v<Version>.rbxm`: the asset version bundle `key`'s
    /// manifest line pins, as uploaded (a line without a version: `asset-<AssetId>-<line digest>.rbxm`).
    fn bundle_file(&mut self, project: &Path, key: &str) -> Result<PathBuf, String> {
        let name = self.manifest(project)?.file_name(key).ok_or_else(|| format!("{NOT_IN_MANIFEST} {key}'s AssetId"))?;
        Ok(self.directory()?.join(name))
    }

    /// Removes the file the worker's `bundle` command wrote for `key` (`<sha256 of [project folder, key]>-<manifest
    /// line digest>.rbxm`: the children of the bundle's instance) and its plan, which nothing reads now.
    fn forget_members_file(&mut self, project: &Path, key: &str) {
        let Ok(entry) = self.manifest(project).map(|manifest| manifest.entry(key).to_string()) else { return };
        let Ok(directory) = self.directory() else { return };
        let file = directory.join(format!("{}-{entry}.rbxm", bundle_digest(project, key)));
        let _ = std::fs::remove_file(converted_path(&file));
        let _ = std::fs::remove_file(file);
    }

    fn manifest(&mut self, project: &Path) -> Result<&Manifest, String> {
        if self.manifest.as_ref().is_none_or(|manifest| manifest.project != project) {
            self.manifest = Some(Manifest::read(project)?);
        }
        Ok(self.manifest.as_ref().expect("read"))
    }
}

/// The asset manifest a source reads bundles by: its digest, and each entry's own (the digest of
/// its line) with the asset and version the line pins.
struct Manifest {
    project: PathBuf,
    digest: String,
    entries: FxHashMap<String, ManifestLine>,
}

struct ManifestLine {
    digest: String,
    /// AssetId, and Version when the line pins one
    asset: Option<(u64, Option<u64>)>,
}

impl Manifest {
    fn read(project: &Path) -> Result<Manifest, String> {
        let path = project.join(MANIFEST);
        crate::files::note(&path);
        let bytes = std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        let mut entries = FxHashMap::default();
        // ["Visuals/Hazards"] = { AssetId = 1, Version = 2, AssetVersionId = 3, Hash = "...", ... },
        for line in text.lines() {
            let Some((key, table)) = line.trim().strip_prefix("[\"").and_then(|rest| rest.split_once("\"] = ")) else { continue };
            if !key.contains('\\') && table.contains("AssetId") && table.contains("Version") {
                let asset = number_field(table, "AssetId").map(|id| (id, number_field(table, "Version")));
                entries.insert(key.to_string(), ManifestLine { digest: short_digest(table), asset });
            }
        }
        Ok(Manifest { project: project.to_path_buf(), digest: short_digest(&text), entries })
    }

    /// An entry's digest; the whole manifest's for an entry not on a line of its own.
    fn entry(&self, key: &str) -> &str {
        self.entries.get(key).map_or(&self.digest, |line| &line.digest)
    }

    /// The asset version an entry on a line of its own pins, as the asset worker names it (what
    /// `InsertService:LoadAssetVersion` loads):
    /// `rbxassetid://<AssetId>?version=<Version>`, or the asset's current version for a line without one.
    fn uri(&self, key: &str) -> Option<String> {
        Some(match self.entries.get(key)?.asset? {
            (asset, Some(version)) => format!("rbxassetid://{asset}?version={version}"),
            (asset, None) => format!("rbxassetid://{asset}"),
        })
    }

    /// The name of the file holding that asset version.
    fn file_name(&self, key: &str) -> Option<String> {
        let line = self.entries.get(key)?;
        Some(match line.asset? {
            (asset, Some(version)) => format!("asset-{asset}-v{version}.rbxm"),
            (asset, None) => format!("asset-{asset}-{}.rbxm", line.digest),
        })
    }
}

/// The number in field `name = <digits>` of a table's text (not a field whose name ends with it).
fn number_field(table: &str, name: &str) -> Option<u64> {
    let mut from = 0;
    while let Some(found) = table[from..].find(name) {
        let at = from + found;
        from = at + name.len();
        if table[..at].chars().next_back().is_some_and(|before| before.is_ascii_alphanumeric() || before == '_') {
            continue;
        }
        let Some(value) = table[from..].trim_start().strip_prefix('=') else { continue };
        let value = value.trim_start();
        let digits = value.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            return value[..digits].parse().ok();
        }
    }
    None
}

/// The string in field `name = "<text>"` of a table's text (not a field whose name ends with it).
fn string_field<'a>(table: &'a str, name: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(found) = table[from..].find(name) {
        let at = from + found;
        from = at + name.len();
        if table[..at].chars().next_back().is_some_and(|before| before.is_ascii_alphanumeric() || before == '_') {
            continue;
        }
        let Some(value) = table[from..].trim_start().strip_prefix('=') else { continue };
        let Some(text) = value.trim_start().strip_prefix('"') else { continue };
        let text = &text[..text.find('"')?];
        return (!text.contains('\\')).then_some(text);
    }
    None
}

/// The manifest's aliases, `["<key>"] = { AliasOf = "<path>", ... },`: the model at that path, copied to the key's path
/// as the game's installer copies it. Each key comes with the path its aliases end at: an alias of an alias is followed,
/// and a loop stops where it closes.
fn aliases_in(project: &Path) -> BTreeMap<String, String> {
    let Ok(text) = std::fs::read_to_string(project.join(MANIFEST)) else { return BTreeMap::new() };
    let direct: FxHashMap<&str, &str> = text
        .lines()
        .filter(|line| line.contains("AliasOf"))
        .filter_map(|line| {
            let (key, table) = line.trim().strip_prefix("[\"").and_then(|rest| rest.split_once("\"] = "))?;
            (!key.contains('\\')).then_some(())?;
            Some((key, string_field(table, "AliasOf")?))
        })
        .collect();
    direct
        .iter()
        .map(|(&key, &target)| {
            // A direct alias needs no cycle detection.
            if !direct.contains_key(target) {
                return (key.to_owned(), target.to_owned());
            }
            let mut at = key;
            let mut seen: FxHashSet<&str> = FxHashSet::default();
            while let Some(next) = direct.get(at) {
                if !seen.insert(at) {
                    break;
                }
                at = next;
            }
            (key.to_owned(), at.to_owned())
        })
        .collect()
}

fn short_digest(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(text.as_bytes());
    format!("{:016x}", u64::from_be_bytes(digest[..8].try_into().unwrap()))
}

/// sha256 of JSON [project folder, key]: the names roblox-ui-renderer's asset helper gives bundle files
fn bundle_digest(project: &Path, key: &str) -> String {
    use sha2::{Digest, Sha256};
    let name = serde_json::to_string(&json!([project, key])).unwrap_or_default();
    Sha256::digest(name.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn write_atomic(path: &Path, bytes: &[u8]) {
    let _ = crate::files::write_atomic(path, bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_paths_resolve_directories_and_leave_names_for_native_search() {
        // a bare name stays bare on Unix; Windows searches for it in the client, and a missing one is a lookup failure
        #[cfg(not(windows))]
        assert_eq!(resolve_executable(Path::new("worker")).unwrap(), Path::new("worker"));
        #[cfg(windows)]
        assert!(resolve_executable(Path::new("ree_missing_test_worker.exe")).unwrap_err().contains("program not found"));
        assert_eq!(resolve_executable(Path::new("./worker")).unwrap(), absolute_path(Path::new("./worker")).unwrap());
        assert_eq!(resolve_executable(Path::new("helpers/worker")).unwrap(), absolute_path(Path::new("helpers/worker")).unwrap());
        #[cfg(windows)]
        assert_eq!(resolve_executable(Path::new(r"helpers\worker.exe")).unwrap(), absolute_path(Path::new(r"helpers\worker.exe")).unwrap());
    }

    /// Bundles from a source: a model file per key
    struct Files(PathBuf);

    impl BundleSource for Files {
        fn catalog(&mut self, _: &Path) -> Result<Vec<String>, String> {
            Ok(vec!["Models/Clone".into(), "Models/Descendants".into(), "Models/Query".into()])
        }

        fn bundle(&mut self, _: &Path, _: &str) -> Result<PathBuf, String> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn cloning_and_enumerating_materialize_real_bundle_children() {
        use crate::{Options, lua};
        use rbx_dom_weak::{InstanceBuilder, types::Vector3};
        let directory = std::env::temp_dir().join(format!("ree-model-mount-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&directory).unwrap();
        let model_file = directory.join("model.rbxm");
        let dom = WeakDom::new(InstanceBuilder::new("DataModel").with_child(InstanceBuilder::new("Part").with_name("RealPart").with_property("Size", Vector3::new(2., 3., 4.))));
        let mut bytes = Vec::new();
        rbx_binary::to_writer(&mut bytes, &dom, dom.root().children()).unwrap();
        std::fs::write(&model_file, bytes).unwrap();
        let engine = Engine::new(Options::default()).unwrap();
        let vm = mlua::Lua::new();
        lua::start(&vm, &engine).unwrap();
        let root = folder(&engine, engine.world().game, "TestModels");
        let mut pending = FxHashMap::default();
        for name in ["Clone", "Descendants", "Query"] {
            pending.insert(folder(&engine, root, name), vec![format!("Models/{name}")]);
        }
        engine.state.borrow_mut().project.model_assets = ModelAssets { source: Some(Box::new(Files(model_file))), project: directory.clone(), pending, ..Default::default() };
        let module = {
            let mut state = engine.state.borrow_mut();
            core::create_named(&mut state, &engine.reflection, engine.reflection.class_id("ModuleScript").unwrap(), "Test")
        };
        let env = lua::modules::environment(&vm, &engine, module).unwrap();
        env.set("Models", lua::instance_value(&vm, &engine, root).unwrap()).unwrap();
        vm.load(r#"
            local Copy = Models:FindFirstChild("Clone"):Clone()
            assert(Copy.RealPart.Size == Vector3.new(2, 3, 4))
            local Descendants = Models.Descendants:GetDescendants()
            assert(#Descendants == 1 and Descendants[1].Name == "RealPart")
            local Results = Models.Query:QueryDescendants("Part")
            assert(#Results == 1 and Results[1].Name == "RealPart")
        "#).set_environment(env).exec().unwrap();
        let mut state = engine.state.borrow_mut();
        assert!(state.project.model_assets.pending.is_empty());
        state.project.model_assets.source = None;
        drop(state);
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// Bundles as uploaded (a model file per key), and the keys fetched in order
    struct Uploaded(FxHashMap<String, PathBuf>, Rc<RefCell<Vec<String>>>);

    impl BundleSource for Uploaded {
        fn catalog(&mut self, _: &Path) -> Result<Vec<String>, String> {
            Ok(self.0.keys().cloned().collect())
        }

        fn bundle(&mut self, _: &Path, key: &str) -> Result<PathBuf, String> {
            self.1.borrow_mut().push(key.to_string());
            self.0.get(key).cloned().ok_or_else(|| format!("no bundle {key}"))
        }

        fn shape(&self) -> BundleShape {
            BundleShape::Uploaded
        }
    }

    fn write_model(file: &Path, dom: &WeakDom) {
        let mut bytes = Vec::new();
        rbx_binary::to_writer(&mut bytes, dom, dom.root().children()).unwrap();
        std::fs::write(file, bytes).unwrap();
    }

    /// A machine as uploaded: a Model with a PrimaryPart, attributes and tags.
    fn machine(name: &str) -> WeakDom {
        use rbx_dom_weak::{
            InstanceBuilder,
            types::{Attributes, Tags, Variant, Vector3},
        };
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let mut attributes = Attributes::new();
        attributes.insert("Reach".into(), Variant::Float64(5.0));
        let mut tags = Tags::new();
        tags.push("Machine");
        let model = dom.insert(dom.root_ref(), InstanceBuilder::new("Model").with_name(name).with_property("Attributes", attributes).with_property("Tags", tags));
        let controller = dom.insert(model, InstanceBuilder::new("AnimationController"));
        dom.insert(controller, InstanceBuilder::new("Animator"));
        let body = dom.insert(model, InstanceBuilder::new("MeshPart").with_name("Body").with_property("Size", Vector3::new(4., 5., 6.)));
        let bone = dom.insert(body, InstanceBuilder::new("Bone").with_name("Root"));
        dom.insert(bone, InstanceBuilder::new("Bone").with_name("Neck"));
        dom.get_by_ref_mut(model).unwrap().properties.insert("PrimaryPart".into(), Variant::Ref(body));
        dom
    }

    /// The instance at an uploaded bundle's path is the bundle's own, however a script reaches it:
    /// indexed, found, waited for, listed then touched, tested by class or listed among descendants,
    /// and it is the one instance a script holds; a folder bundle keeps its folder (and its values),
    /// a bundle at a path below it lands inside it, a loose bundle's members go into the folder above,
    /// one that is not one instance mounts in a folder as before, and a bundle nothing looked at is
    /// not fetched, until CollectionService lists a tag its instances carry (GetTagged imports it).
    #[test]
    fn an_uploaded_bundle_is_its_instance_at_its_path() {
        use crate::{Options, lua};
        use rbx_dom_weak::{
            InstanceBuilder,
            types::{Attributes, Variant},
        };
        let directory = scratch("uploaded");
        let machine_file = directory.join("machine.rbxm");
        write_model(&machine_file, &machine("Machine File"));
        let units_file = directory.join("units.rbxm");
        {
            let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
            let mut attributes = Attributes::new();
            attributes.insert("Version".into(), Variant::Float64(3.0));
            let units = dom.insert(dom.root_ref(), InstanceBuilder::new("Folder").with_name("Units").with_property("Attributes", attributes));
            let old = dom.insert(units, InstanceBuilder::new("Model").with_name("Old"));
            let torso = dom.insert(old, InstanceBuilder::new("Part").with_name("Torso"));
            dom.get_by_ref_mut(old).unwrap().properties.insert("PrimaryPart".into(), Variant::Ref(torso));
            write_model(&units_file, &dom);
        }
        let nested_file = directory.join("nested.rbxm");
        {
            let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
            let nested = dom.insert(dom.root_ref(), InstanceBuilder::new("Model").with_name("Nested"));
            dom.insert(nested, InstanceBuilder::new("Part").with_name("Head"));
            write_model(&nested_file, &dom);
        }
        let loose_file = directory.join("loose.rbxm");
        {
            let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
            let content = dom.insert(dom.root_ref(), InstanceBuilder::new("Folder").with_name("Content"));
            dom.insert(content, InstanceBuilder::new("Model").with_name("Sword"));
            dom.insert(content, InstanceBuilder::new("Part").with_name("Shield"));
            write_model(&loose_file, &dom);
        }
        let two_file = directory.join("two.rbxm");
        {
            let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
            dom.insert(dom.root_ref(), InstanceBuilder::new("Part").with_name("A"));
            dom.insert(dom.root_ref(), InstanceBuilder::new("Part").with_name("B"));
            write_model(&two_file, &dom);
        }
        let mut files: FxHashMap<String, PathBuf> = FxHashMap::default();
        for name in ["ByIndex", "ByFind", "ByWait", "ByList", "Untouched"] {
            files.insert(format!("Models/Machines/{name}"), machine_file.clone());
        }
        files.insert("Models/Classes/ByClass".into(), machine_file.clone());
        files.insert("Models/WhichIsA/ByWhichIsA".into(), machine_file.clone());
        files.insert("Models/Deep/Below/ByDescendants".into(), machine_file.clone());
        files.insert("Models/Units".into(), units_file);
        files.insert("Models/Units/Nested".into(), nested_file);
        files.insert("Models/Items/_Loose".into(), loose_file);
        files.insert("Models/Odd/Two".into(), two_file);
        let mut keys: Vec<String> = files.keys().cloned().collect();
        crate::sort::ord(&mut keys);

        let engine = Engine::new(Options::default()).unwrap();
        let vm = mlua::Lua::new();
        lua::start(&vm, &engine).unwrap();
        let root = folder(&engine, engine.world().game, "Assets");
        let pending = place_all(&engine, root, keys.iter().map(String::as_str), BundleShape::Uploaded);
        let fetched = Rc::new(RefCell::new(Vec::new()));
        engine.state.borrow_mut().project.model_assets = ModelAssets { source: Some(Box::new(Uploaded(files, fetched.clone()))), shape: BundleShape::Uploaded, project: directory.clone(), pending, ..Default::default() };
        let untouched = {
            let state = engine.state.borrow();
            let machines = state.dom.find_child(state.dom.find_child(root, b"Models").unwrap(), b"Machines").unwrap();
            state.dom.find_child(machines, b"Untouched").unwrap()
        };
        let module = {
            let mut state = engine.state.borrow_mut();
            core::create_named(&mut state, &engine.reflection, engine.reflection.class_id("ModuleScript").unwrap(), "Test")
        };
        let env = lua::modules::environment(&vm, &engine, module).unwrap();
        env.set("Assets", lua::instance_value(&vm, &engine, root).unwrap()).unwrap();
        vm.load(r#"
            local Machines = Assets.Models.Machines
            local function Check(Machine, Name, Parent)
                assert(Machine.Name == Name, Name)
                assert(Machine.ClassName == "Model" and Machine:IsA("Model"), Name .. " is a " .. Machine.ClassName)
                assert(Machine.Parent == Parent, Name)
                assert(Machine.PrimaryPart == Machine.Body, Name)
                assert(Machine:GetAttribute("Reach") == 5 and Machine:HasTag("Machine"), Name)
                assert(#Machine:GetChildren() == 2 and Machine.Body.Root.Neck:IsA("Bone"), Name)
            end
            local ByIndex = Machines.ByIndex
            Check(ByIndex, "ByIndex", Machines)
            assert(Machines:FindFirstChild("ByIndex") == ByIndex and Machines:WaitForChild("ByIndex") == ByIndex)
            Check(Machines:FindFirstChild("ByFind"), "ByFind", Machines)
            Check(Machines:WaitForChild("ByWait"), "ByWait", Machines)
            local Listed
            for _, Child in Machines:GetChildren() do
                if Child.Name == "ByList" then
                    Listed = Child
                end
            end
            assert(Listed:IsA("Model") and Machines.ByList == Listed)
            Check(Listed, "ByList", Machines)
            Check(Assets.Models.Classes:FindFirstChildOfClass("Model"), "ByClass", Assets.Models.Classes)
            Check(Assets.Models.WhichIsA:FindFirstChildWhichIsA("Model"), "ByWhichIsA", Assets.Models.WhichIsA)
            local Found
            for _, Item in Assets.Models.Deep:GetDescendants() do
                if Item.Name == "ByDescendants" then
                    Found = Item
                end
            end
            Check(Found, "ByDescendants", Assets.Models.Deep.Below)
            local Copy = ByIndex:Clone()
            assert(Copy.ClassName == "Model" and Copy.PrimaryPart == Copy.Body and Copy:GetAttribute("Reach") == 5)

            local Units = Assets.Models.Units
            assert(Units.ClassName == "Folder" and Units:GetAttribute("Version") == 3)
            assert(Units.Old.ClassName == "Model" and Units.Old.PrimaryPart == Units.Old.Torso)
            assert(Units.Nested.ClassName == "Model" and Units.Nested.Head:IsA("Part") and Units.Nested.Parent == Units)
            assert(#Units:GetChildren() == 2)

            local Items = Assets.Models.Items
            assert(Items.ClassName == "Folder" and Items.Sword.ClassName == "Model" and Items.Shield.ClassName == "Part")
            assert(Items:FindFirstChild("Content") == nil and #Items:GetChildren() == 2)

            local Two = Assets.Models.Odd.Two
            assert(Two.ClassName == "Folder" and Two.A:IsA("Part") and Two.B:IsA("Part"))
        "#).set_environment(env).exec().unwrap();

        let fetched = fetched.borrow();
        assert!(!fetched.iter().any(|key| key == "Models/Machines/Untouched"), "fetched only what was looked at: {fetched:?}");
        assert_eq!(fetched.len(), keys.len() - 1, "{fetched:?}");
        let state = engine.state.borrow();
        let assets = &state.project.model_assets;
        assert_eq!(assets.pending.len(), 1, "the untouched bundle still waits");
        assert_eq!(assets.pending.get(&untouched).map(Vec::as_slice), Some(&["Models/Machines/Untouched".to_string()][..]));
        let placeholder = state.dom.at(untouched);
        assert!(placeholder.has(flags::BUNDLE_ROOT) && &*engine.reflection.class(placeholder.class).name == "Folder");
        drop(state);
        drop(fetched);
        // CollectionService lists every machine, the untouched one imported for it, as the game has every bundle in place
        let env = lua::modules::environment(&vm, &engine, module).unwrap();
        env.set("Assets", lua::instance_value(&vm, &engine, root).unwrap()).unwrap();
        vm.load(r#"
            local Tagged = game:GetService("CollectionService"):GetTagged("Machine")
            assert(#Tagged == 8, #Tagged)
            assert(table.find(Tagged, Assets.Models.Machines.ByIndex) and table.find(Tagged, Assets.Models.Machines.Untouched))
            assert(Assets.Models.Machines.Untouched.ClassName == "Model")
        "#).set_environment(env).exec().unwrap();
        let mut state = engine.state.borrow_mut();
        assert!(state.project.model_assets.pending.is_empty(), "the untouched bundle waits");
        state.project.model_assets.source = None;
        drop(state);
        let _ = std::fs::remove_dir_all(directory);
    }

    /// A source that answers nothing, its bundle files counted as asked for (the tag lookups below read the index only)
    struct Silent(Rc<RefCell<usize>>, BundleShape);

    impl BundleSource for Silent {
        fn catalog(&mut self, _: &Path) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }

        fn bundle(&mut self, _: &Path, key: &str) -> Result<PathBuf, String> {
            *self.0.borrow_mut() += 1;
            Err(format!("no bundle {key}"))
        }

        fn cached(&mut self, _: &Path, _: &str) -> Option<PathBuf> {
            *self.0.borrow_mut() += 1;
            None
        }

        fn shape(&self) -> BundleShape {
            self.1
        }
    }

    /// An engine with a project at `directory` whose bundles come from `source` (no mount: the tag lookups alone), its tag index
    /// the test's own file (other tests write the state dir's at once)
    fn tag_engine(directory: &Path, source: Box<dyn BundleSource>, shape: BundleShape) -> Rc<Engine> {
        tag_engine_at(directory, &directory.join("tags.json"), source, shape)
    }

    /// [`tag_engine`] with the tag index in `index` (a state dir's, which the projects run from it share)
    fn tag_engine_at(directory: &Path, index: &Path, source: Box<dyn BundleSource>, shape: BundleShape) -> Rc<Engine> {
        let engine = Engine::new(crate::Options::default()).unwrap();
        let tags = Some(Box::new(TagIndex::load(index.to_path_buf())));
        engine.state.borrow_mut().project.model_assets = ModelAssets { source: Some(source), shape, project: directory.to_path_buf(), tags, ..Default::default() };
        engine
    }

    /// The tags of a bundle whose manifest line pins its asset version are read once and kept: a later engine (another run) finds
    /// them in the index without asking its source anything, for a source of the same shape only; and one that cannot be read
    /// is asked again only once the retry wait has passed
    #[test]
    fn a_versions_tags_are_read_once_and_a_failure_is_asked_again_later() {
        let directory = scratch("tag-versions");
        let manifest = directory.join(MANIFEST);
        std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        let id = 8_000_000_000u64 + (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() % 1_000_000_000) as u64;
        std::fs::write(&manifest, format!("return {{\n\t[\"Models/Machine\"] = {{ AssetId = {id}, Version = 1 }},\n}}\n")).unwrap();
        let machine_file = directory.join("machine.rbxm");
        write_model(&machine_file, &machine("Machine"));
        let mut files: FxHashMap<String, PathBuf> = FxHashMap::default();
        files.insert("Models/Machine".into(), machine_file);
        let fetched = Rc::new(RefCell::new(Vec::new()));
        let first = tag_engine(&directory, Box::new(Uploaded(files, fetched.clone())), BundleShape::Uploaded);
        let key = vec!["Models/Machine".to_string()];
        assert_eq!(tags_for(&first, &key).get("Models/Machine").map(Vec::as_slice), Some(&["Machine".to_string()][..]));
        assert_eq!(fetched.borrow().len(), 1, "the first read fetched the bundle once");
        remember(&first);
        let asked = Rc::new(RefCell::new(0));
        let later = tag_engine(&directory, Box::new(Silent(asked.clone(), BundleShape::Uploaded)), BundleShape::Uploaded);
        assert_eq!(tags_for(&later, &key).get("Models/Machine").map(Vec::as_slice), Some(&["Machine".to_string()][..]));
        assert_eq!(*asked.borrow(), 0, "a later run asked its source for a version the index holds");
        // (another shape: not that entry; its source is asked, fails, and is asked again only after the wait)
        let members = tag_engine(&directory, Box::new(Silent(asked.clone(), BundleShape::Members)), BundleShape::Members);
        assert!(tags_for(&members, &key).is_empty());
        let once = *asked.borrow();
        assert!(once > 0, "a members source was answered by an uploaded file's tags");
        assert!(tags_for(&members, &key).is_empty());
        assert_eq!(*asked.borrow(), once, "a failure was asked again at once");
        std::thread::sleep(TAG_RETRY + std::time::Duration::from_millis(50));
        assert!(tags_for(&members, &key).is_empty());
        assert!(*asked.borrow() > once, "a failure was not asked again after the wait");
        for engine in [first, later, members] {
            engine.state.borrow_mut().project.model_assets.source = None;
        }
        let _ = std::fs::remove_dir_all(directory);
    }

    /// The tag index reads none from a file that is not one, keeps a version's entry for good and a file's while that file is as
    /// it was (an older stamp of a path that is still there, and a file that is gone, drop out), and merges what another run
    /// wrote there meanwhile
    #[test]
    fn the_tag_index_merges_and_keeps_only_current_files() {
        let directory = scratch("tag-index");
        let file = directory.join("tags.json");
        std::fs::write(&file, b"not an index").unwrap();
        let mut index = TagIndex::load(file.clone());
        assert!(index.entries.is_empty(), "a file that is not an index read as one");
        let bundle = directory.join("bundle.rbxm");
        std::fs::write(&bundle, b"bundle").unwrap();
        let current = file_entry(&bundle).unwrap();
        index.entries.insert("v:asset-1-v2".into(), vec!["Tagged".into()]);
        index.entries.insert(current.clone(), vec!["Here".into()]);
        index.entries.insert(format!("f:{}|1|1", bundle.display()), vec!["Older".into()]);
        index.entries.insert(format!("f:{}|5|5", directory.join("gone.rbxm").display()), vec!["Gone".into()]);
        index.learned = true;
        // (another run's, written after this one read the file)
        std::fs::write(&file, br#"{"v:asset-9-v9":["Other"]}"#).unwrap();
        index.save();
        let mut entries: Vec<String> = read_tag_entries(&file).into_keys().collect();
        crate::sort::ord(&mut entries);
        let mut expected = vec!["v:asset-1-v2".to_string(), "v:asset-9-v9".to_string(), current];
        crate::sort::ord(&mut expected);
        assert_eq!(entries, expected);
        let reloaded = TagIndex::load(file);
        assert_eq!(reloaded.entries.get("v:asset-1-v2").map(Vec::as_slice), Some(&["Tagged".to_string()][..]));
        let _ = std::fs::remove_dir_all(directory);
    }

    /// Projects (or branches) run from one state dir share its tag index: each one's save keeps the versions the others learned,
    /// one whose manifest does not read too, so a later run of the first finds its versions' tags without asking its source
    #[test]
    fn projects_sharing_a_tag_index_keep_each_others_versions() {
        let directory = scratch("tag-index-projects");
        let index = directory.join("state").join("tags.json");
        let id = 7_000_000_000u64 + (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() % 1_000_000_000) as u64;
        // a project at `name` pinning `pins` (key, asset id), its bundles in its own folder
        let project = |name: &str, pins: &[(&str, u64)]| {
            let at = directory.join(name);
            let manifest = at.join(MANIFEST);
            std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
            let lines: Vec<String> = pins.iter().map(|(key, asset)| format!("	[\"{key}\"] = {{ AssetId = {asset}, Version = 1 }},")).collect();
            std::fs::write(&manifest, format!("return {{
{}
}}
", lines.join("
"))).unwrap();
            let mut files: FxHashMap<String, PathBuf> = FxHashMap::default();
            for (key, _) in pins {
                let file = at.join(format!("{}.rbxm", key.replace('/', "_")));
                write_model(&file, &machine("Machine"));
                files.insert(key.to_string(), file);
            }
            (at, files)
        };
        let learn = |at: &Path, files: FxHashMap<String, PathBuf>, key: &str| {
            let engine = tag_engine_at(at, &index, Box::new(Uploaded(files, Rc::new(RefCell::new(Vec::new())))), BundleShape::Uploaded);
            assert_eq!(tags_for(&engine, &[key.to_string()]).get(key).map(Vec::as_slice), Some(&["Machine".to_string()][..]), "{key}");
            remember(&engine);
            engine.state.borrow_mut().project.model_assets.source = None;
        };
        let (first, first_files) = project("first", &[("Models/Machine", id)]);
        learn(&first, first_files, "Models/Machine");
        let (second, second_files) = project("second", &[("Models/Other", id + 1)]);
        learn(&second, second_files, "Models/Other");
        // (a project whose manifest does not read: its bundles are known by file alone)
        let (broken, broken_files) = project("broken", &[("Models/Broken", id + 2)]);
        std::fs::write(broken.join(MANIFEST), "return {").unwrap();
        learn(&broken, broken_files, "Models/Broken");
        let entries = read_tag_entries(&index);
        for asset in [id, id + 1] {
            let entry = format!("v:uploaded:asset-{asset}-v1");
            assert_eq!(entries.get(&entry).map(Vec::as_slice), Some(&["Machine".to_string()][..]), "{entry} went: {entries:?}");
        }
        let asked = Rc::new(RefCell::new(0));
        let again = tag_engine_at(&first, &index, Box::new(Silent(asked.clone(), BundleShape::Uploaded)), BundleShape::Uploaded);
        assert_eq!(tags_for(&again, &["Models/Machine".to_string()]).get("Models/Machine").map(Vec::as_slice), Some(&["Machine".to_string()][..]));
        assert_eq!(*asked.borrow(), 0, "the first project's later run asked its source for a version the index held");
        again.state.borrow_mut().project.model_assets.source = None;
        let _ = std::fs::remove_dir_all(directory);
    }

    /// An alias line (`AliasOf`) is a copy of the model it names, made at the alias's path when a script asks for that path,
    /// as the game's installer makes it: found, waited for or indexed by name (its folders too), named as its path's last
    /// segment, its model's bundle imported for it and left in place. An alias of a model inside a folder bundle lands in
    /// that bundle's own folder, an alias of an alias is followed, an alias nothing asked for is not made (a listing does
    /// not make it), and an alias of a part, of a path no bundle holds or of itself is not made.
    #[test]
    fn an_alias_is_a_copy_of_the_model_it_names() {
        use crate::{Options, lua};
        use rbx_dom_weak::{InstanceBuilder, types::Variant};
        let directory = scratch("aliases");
        let file = directory.join(MANIFEST);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, r#"return {
	["Models/Racing/Steed"] = { AliasOf = "Models/Stables/Horse", ModelHash = "1:2" },
	["Models/Racing/Pony"] = { AliasOf = "Models/Racing/Steed" },
	["Models/Racing/Shield"] = { AliasOf = "Models/Arena/Hall/Shield" },
	["Models/Racing/Missing"] = { AliasOf = "Models/Stables/Nothing" },
	["Models/Arena/Hall/Copy"] = { AliasOf = "Models/Arena/Hall/Giant" },
	["Models/Arena/Hall/Spare"] = { AliasOf = "Models/Arena/Hall/Giant" },
	["Models/Loop/A"] = { AliasOf = "Models/Loop/B" },
	["Models/Loop/B"] = { AliasOf = "Models/Loop/A" },
	["Models/Stables/Horse"] = { AssetId = 1, Version = 1 },
	["Models/Arena"] = { AssetId = 2, Version = 1 },
}
"#).unwrap();
        let aliases = aliases_in(&directory);
        assert_eq!(aliases.len(), 8);
        assert_eq!(aliases["Models/Racing/Pony"], "Models/Stables/Horse");
        assert_eq!(aliases["Models/Loop/A"], "Models/Loop/A");
        assert!(!aliases.contains_key("Models/Stables/Horse"));
        let horse_file = directory.join("horse.rbxm");
        write_model(&horse_file, &machine("Horse File"));
        let arena_file = directory.join("arena.rbxm");
        {
            let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
            let arena = dom.insert(dom.root_ref(), InstanceBuilder::new("Folder").with_name("Arena"));
            let hall = dom.insert(arena, InstanceBuilder::new("Folder").with_name("Hall"));
            let giant = dom.insert(hall, InstanceBuilder::new("Model").with_name("Giant"));
            let torso = dom.insert(giant, InstanceBuilder::new("Part").with_name("Torso"));
            dom.get_by_ref_mut(giant).unwrap().properties.insert("PrimaryPart".into(), Variant::Ref(torso));
            dom.insert(hall, InstanceBuilder::new("Part").with_name("Shield"));
            write_model(&arena_file, &dom);
        }
        let mut files: FxHashMap<String, PathBuf> = FxHashMap::default();
        files.insert("Models/Stables/Horse".into(), horse_file);
        files.insert("Models/Arena".into(), arena_file);
        let mut keys: Vec<String> = files.keys().cloned().collect();
        crate::sort::ord(&mut keys);

        let engine = Engine::new(Options::default()).unwrap();
        let vm = mlua::Lua::new();
        lua::start(&vm, &engine).unwrap();
        let root = folder(&engine, engine.world().game, "Assets");
        let pending = place_all(&engine, root, keys.iter().map(String::as_str), BundleShape::Uploaded);
        let fetched = Rc::new(RefCell::new(Vec::new()));
        engine.state.borrow_mut().project.model_assets = ModelAssets {
            source: Some(Box::new(Uploaded(files, fetched.clone()))),
            shape: BundleShape::Uploaded,
            project: directory.clone(),
            pending,
            root: Some(root),
            aliases,
            ..Default::default()
        };
        let module = {
            let mut state = engine.state.borrow_mut();
            core::create_named(&mut state, &engine.reflection, engine.reflection.class_id("ModuleScript").unwrap(), "Test")
        };
        let env = lua::modules::environment(&vm, &engine, module).unwrap();
        env.set("Assets", lua::instance_value(&vm, &engine, root).unwrap()).unwrap();
        vm.load(r#"
            assert(#Assets.Models:GetChildren() == 2, "a listing makes no alias or alias folder")
            assert(Assets.Models:FindFirstChild("Rac") == nil, "a partial folder name is not an alias path")
            assert(Assets.Models:FindFirstChild("RacingZ") == nil, "a missing folder after the last alias")
            local Racing = Assets.Models:FindFirstChild("Racing")
            assert(Racing and Racing.ClassName == "Folder", "the aliases' folder, asked for")
            local Steed = Racing:FindFirstChild("Steed")
            assert(Steed and Steed.ClassName == "Model" and Steed.Name == "Steed" and Steed.Parent == Racing, "the alias")
            assert(Steed.PrimaryPart == Steed.Body and Steed:GetAttribute("Reach") == 5 and Steed:HasTag("Machine"), "a copy of the horse")
            assert(Racing:FindFirstChild("Steed") == Steed, "made once")
            local Horse = Assets.Models.Stables.Horse
            assert(Horse ~= Steed and Horse.Name == "Horse" and Horse.PrimaryPart == Horse.Body, "the horse stays where it is")
            assert(Racing:WaitForChild("Pony").PrimaryPart.Name == "Body", "an alias of an alias")
            assert(Racing:FindFirstChild("Shield") == nil and Racing:FindFirstChild("Missing") == nil, "an alias of a part or of nothing")
            assert(#Racing:GetChildren() == 2, "the aliases asked for")
            local Arena = Assets.Models.Arena
            assert(Arena.ClassName == "Folder" and #Arena:GetChildren() == 1, "the bundle has its one hall")
            assert(#Arena.Hall:GetChildren() == 2, "the hall as the bundle holds it")
            local Copy = Arena.Hall.Copy
            assert(Copy.ClassName == "Model" and Copy.PrimaryPart == Copy.Torso and Copy ~= Arena.Hall.Giant, "an alias inside a folder bundle")
            assert(#Arena.Hall:GetChildren() == 3, "the hall holds the giant, the shield and the copy, not the spare")
            assert(Assets.Models.Loop:FindFirstChild("A") == nil and Assets.Models.Loop:FindFirstChild("B") == nil, "a loop")
        "#).set_environment(env.clone()).exec().unwrap();

        let mut fetched = fetched.borrow().clone();
        crate::sort::ord(&mut fetched);
        assert_eq!(fetched, ["Models/Arena", "Models/Stables/Horse"], "each bundle fetched once");
        let mut state = engine.state.borrow_mut();
        assert!(state.project.model_assets.pending.is_empty());
        state.project.model_assets.source = None;
        drop(state);
        let _ = std::fs::remove_dir_all(directory);
    }

    /// rur.json `modelAssets.policy` names a module of the project the run requires and asks, as a game's asset installer asks
    /// its policy before it makes an alias: `IsUnavailable(path)` for each alias's own path, then, when that is available,
    /// for the path its aliases end at. A truthy answer for either withholds the alias, and so its folders made for it; the
    /// others are made as without a policy. A policy that cannot answer is reported, and then no alias is made.
    #[test]
    fn a_policy_module_withholds_the_aliases_it_calls_unavailable() {
        use crate::{Options, lua};
        let directory = scratch("alias-policy");
        let file = directory.join(MANIFEST);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, r#"return {
	["Models/Racing/Steed"] = { AliasOf = "Models/Stables/Horse" },
	["Models/Racing/Steed_Hidden"] = { AliasOf = "Models/Stables/Horse" },
	["Models/Racing/Pony"] = { AliasOf = "Models/Racing/Foal" },
	["Models/Racing/Foal"] = { AliasOf = "Models/Stables/Mare_Hidden" },
	["Models/Racing/Odd"] = { AliasOf = "Models/Stables/Horse" },
	["Models/Shy/Colt_Hidden"] = { AliasOf = "Models/Stables/Horse" },
	["Models/Stables/Horse"] = { AssetId = 1, Version = 1 },
	["Models/Stables/Mare_Hidden"] = { AssetId = 2, Version = 1 },
}
"#).unwrap();
        let horse_file = directory.join("horse.rbxm");
        write_model(&horse_file, &machine("Horse File"));
        let mut files: FxHashMap<String, PathBuf> = FxHashMap::default();
        files.insert("Models/Stables/Horse".into(), horse_file.clone());
        files.insert("Models/Stables/Mare_Hidden".into(), horse_file);
        let mut keys: Vec<String> = files.keys().cloned().collect();
        crate::sort::ord(&mut keys);
        let policy_source = r#"
            local Policy = { Asked = {} }
            function Policy.IsUnavailable(Path)
                table.insert(Policy.Asked, Path)
                if Path == "Models/Racing/Odd" then
                    return "yes"
                end
                return string.sub(Path, -7) == "_Hidden"
            end
            return Policy
        "#;
        // (a run with the policy at `policy`, a module of `source` at ReplicatedStorage.Rules.AssetPolicy; the script's
        // output and the run's warnings)
        let run = |policy: &str, source: &str, script: &str| -> Vec<String> {
            let engine = Engine::new(Options::default()).unwrap();
            let vm = mlua::Lua::new();
            lua::start(&vm, &engine).unwrap();
            let root = folder(&engine, engine.world().game, "Assets");
            let pending = place_all(&engine, root, keys.iter().map(String::as_str), BundleShape::Uploaded);
            {
                let storage = services::get_service(&engine, engine.world().game, "ReplicatedStorage").unwrap();
                let rules = folder(&engine, storage, "Rules");
                let mut state = engine.state.borrow_mut();
                let module = core::create_named(&mut state, &engine.reflection, engine.reflection.class_id("ModuleScript").unwrap(), "AssetPolicy");
                state.dom.at_mut(module).set_source(Some(Rc::from(source.as_bytes())));
                state.dom.attach(module, rules);
            }
            engine.state.borrow_mut().project.model_assets = ModelAssets {
                source: Some(Box::new(Uploaded(files.clone(), Rc::new(RefCell::new(Vec::new()))))),
                shape: BundleShape::Uploaded,
                project: directory.clone(),
                pending,
                root: Some(root),
                aliases: aliases_in(&directory),
                policy: Some(policy.to_string()),
                policy_setting: Some(policy.to_string()),
                ..Default::default()
            };
            let module = {
                let mut state = engine.state.borrow_mut();
                core::create_named(&mut state, &engine.reflection, engine.reflection.class_id("ModuleScript").unwrap(), "Test")
            };
            let env = lua::modules::environment(&vm, &engine, module).unwrap();
            env.set("Assets", lua::instance_value(&vm, &engine, root).unwrap()).unwrap();
            let printed: Vec<String> = vm.load(script).set_environment(env).eval::<Vec<String>>().unwrap();
            let warned = engine.state.borrow().output.entries.iter().filter(|entry| entry.kind == "warn").map(|entry| format!("warn: {}", entry.message)).collect::<Vec<_>>();
            engine.state.borrow_mut().project.model_assets.source = None;
            printed.into_iter().chain(warned).collect()
        };
        let made = run(
            "ReplicatedStorage.Rules.AssetPolicy",
            policy_source,
            r#"
            local Racing = Assets.Models.Racing
            local Found = {}
            for _, Name in { "Steed", "Steed_Hidden", "Pony", "Foal", "Odd" } do
                table.insert(Found, Name .. "=" .. (if Racing:FindFirstChild(Name) then Racing[Name].ClassName else "nil"))
            end
            table.insert(Found, "Shy=" .. tostring(Assets.Models:FindFirstChild("Shy")))
            local Asked = require(game:GetService("ReplicatedStorage").Rules.AssetPolicy).Asked
            table.insert(Found, "asked " .. table.concat(Asked, ", "))
            return Found
            "#,
        );
        assert_eq!(
            made,
            [
                "Steed=Model",
                "Steed_Hidden=nil",
                "Pony=nil",
                "Foal=nil",
                "Odd=nil",
                "Shy=nil",
                "asked Models/Racing/Foal, Models/Stables/Mare_Hidden, Models/Racing/Odd, Models/Racing/Pony, Models/Stables/Mare_Hidden, Models/Racing/Steed, Models/Stables/Horse, Models/Racing/Steed_Hidden, Models/Shy/Colt_Hidden",
            ]
        );
        // (a policy that cannot answer: no alias is made, and the run says why)
        let script = r#"return { "Racing=" .. tostring(Assets.Models:FindFirstChild("Racing")) }"#;
        assert_eq!(run("ReplicatedStorage.Rules.Missing", policy_source, script), ["Racing=nil", "warn: modelAssets.policy ReplicatedStorage.Rules.Missing: no Missing in ReplicatedStorage.Rules; no alias is made"]);
        let raising = "return { IsUnavailable = function(Path) error(\"no verdict for \" .. Path, 0) end }";
        assert_eq!(run("ReplicatedStorage.Rules.AssetPolicy", raising, script), ["Racing=nil", "warn: modelAssets.policy ReplicatedStorage.Rules.AssetPolicy: IsUnavailable(\"Models/Racing/Foal\") raised: no verdict for Models/Racing/Foal; no alias is made"]);
        let _ = std::fs::remove_dir_all(directory);
    }

    /// A bundle's placeholder a listing handed out becomes the bundle's instance when its name and
    /// parent alone are not what a script reads: a write, a method call, any other property.
    #[test]
    fn a_listed_placeholder_becomes_the_instance_when_touched() {
        use crate::{Options, lua};
        let directory = scratch("touched");
        let machine_file = directory.join("machine.rbxm");
        write_model(&machine_file, &machine("Machine File"));
        let mut files: FxHashMap<String, PathBuf> = FxHashMap::default();
        for name in ["Named", "Written", "Called", "Read"] {
            files.insert(format!("Machines/{name}"), machine_file.clone());
        }
        let keys: Vec<String> = files.keys().cloned().collect();
        let engine = Engine::new(Options::default()).unwrap();
        let vm = mlua::Lua::new();
        lua::start(&vm, &engine).unwrap();
        let root = folder(&engine, engine.world().game, "Assets");
        let pending = place_all(&engine, root, keys.iter().map(String::as_str), BundleShape::Uploaded);
        let fetched = Rc::new(RefCell::new(Vec::new()));
        engine.state.borrow_mut().project.model_assets = ModelAssets { source: Some(Box::new(Uploaded(files, fetched.clone()))), shape: BundleShape::Uploaded, project: directory.clone(), pending, ..Default::default() };
        let module = {
            let mut state = engine.state.borrow_mut();
            core::create_named(&mut state, &engine.reflection, engine.reflection.class_id("ModuleScript").unwrap(), "Test")
        };
        let env = lua::modules::environment(&vm, &engine, module).unwrap();
        env.set("Assets", lua::instance_value(&vm, &engine, root).unwrap()).unwrap();
        vm.load(r#"
            local Listed = {}
            for _, Child in Assets.Machines:GetChildren() do
                Listed[Child.Name] = Child
                assert(Child.Parent == Assets.Machines)
            end
            Listed.Written.Name = "Renamed"
            assert(Listed.Written.ClassName == "Model" and Listed.Written.Name == "Renamed")
            assert(Listed.Called:GetAttribute("Reach") == 5)
            assert(Listed.Read.PrimaryPart.Name == "Body")
            assert(Assets.Machines.Renamed == Listed.Written)
        "#).set_environment(env).exec().unwrap();
        let mut fetched = fetched.borrow().clone();
        crate::sort::ord(&mut fetched);
        assert_eq!(fetched, ["Machines/Called", "Machines/Read", "Machines/Written"], "a name read fetched nothing");
        engine.state.borrow_mut().project.model_assets.source = None;
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn manifest_numbers_and_digests_keep_their_exact_spelling() {
        assert_eq!(number_field("AssetVersion = 1, Version = 00012é", "Version"), Some(12));
        assert_eq!(number_field("Version = 18446744073709551616, Version = 2", "Version"), None);
        assert_eq!(number_field("Version = false, Version = 7", "Version"), Some(7));
        assert_eq!(short_digest("abc"), "ba7816bf8f01cfea");
        assert_eq!(short_digest("hello world"), "b94d27b9934d3e08");
    }

    /// The asset version a manifest line pins, as the asset worker names it: fields
    /// read whole (AssetVersionId is not Version) in any order, a missing version the current one.
    #[test]
    fn manifest_lines_name_the_asset_version_they_pin() {
        let project = scratch("manifest");
        let file = project.join(MANIFEST);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, r#"return {
	["Models/Props/Old Lamp"] = { AssetId = 120000000000001, Version = 1, AssetVersionId = 60000000000001, Hash = "78:sha256:1d9d", CloudEdited = true },
	["Models/Reordered"] = { AssetVersionId = 9, Version = 4, AssetId = 7 },
	["Models/Current"] = { AssetId = 8, AssetVersionId = 9 },
	["Models/Props/Lamp (Tall)"] = { AliasOf = "Models/Props/Lamp" },
}
"#).unwrap();
        let manifest = Manifest::read(&project).unwrap();
        assert_eq!(manifest.uri("Models/Props/Old Lamp").as_deref(), Some("rbxassetid://120000000000001?version=1"));
        assert_eq!(manifest.file_name("Models/Props/Old Lamp").as_deref(), Some("asset-120000000000001-v1.rbxm"));
        assert_eq!(manifest.uri("Models/Reordered").as_deref(), Some("rbxassetid://7?version=4"));
        assert_eq!(manifest.uri("Models/Current").as_deref(), Some("rbxassetid://8"));
        assert!(manifest.file_name("Models/Current").is_some_and(|name| name.starts_with("asset-8-") && name.ends_with(".rbxm") && !name.contains("-v")));
        assert_eq!(manifest.uri("Models/Props/Lamp (Tall)"), None);
        assert_eq!(manifest.file_name("Models/Missing"), None);
        let _ = std::fs::remove_dir_all(&project);
    }

    /// The bundle file names roblox-ui-renderer's asset helper (cli/viewports.mjs) gives the same
    /// bundle: sha256 of JSON.stringify([project, key])
    #[test]
    fn bundle_files_are_named_as_the_asset_helper_names_them() {
        use sha2::{Digest, Sha256};
        let name = serde_json::to_string(&json!([Path::new("C:\\work\\game"), "Visuals/Hazards"])).unwrap();
        assert_eq!(name, r#"["C:\\work\\game","Visuals/Hazards"]"#);
        let digest: String = Sha256::digest(name.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(digest, "ab9e9f3a7bb7da958fa8416ad3df4a07b625eb8f1f6c4ca0811c5fdc68a7760d");
        assert_eq!(bundle_digest(Path::new("C:\\work\\game"), "Visuals/Hazards"), digest);
    }

    fn scratch(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!("ree-{name}-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn write_manifest(project: &Path, entries: &[(&str, u64, u64)]) {
        let file = project.join(MANIFEST);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let lines: Vec<String> = entries.iter().map(|(key, id, version)| format!("\t[\"{key}\"] = {{ AssetId = {id}, Version = {version}, Hash = \"x\" }},")).collect();
        std::fs::write(file, format!("return {{\n{}\n}}\n", lines.join("\n"))).unwrap();
    }

    /// A bundle file is named by the asset version its manifest line pins, as uploaded: a new version of
    /// one bundle is another file and the others keep theirs, every project folder pinning a version uses
    /// its one file, the catalog and files a worker wrote are used without it while the manifest holds,
    /// and a file of the children the worker's `bundle` command wrote is never read and goes once its
    /// bundle is used.
    #[test]
    fn bundle_files_follow_their_manifest_entries() {
        let (project, other_project, repo) = (scratch("project"), scratch("other-project"), scratch("repo"));
        write_manifest(&project, &[("Visuals/Hazards", 1, 3), ("Models/Units", 2, 7)]);
        write_manifest(&other_project, &[("Visuals/Hazards", 1, 3)]);
        let mut worker = AssetWorker::new(&repo, true);
        assert_eq!(worker.shape(), BundleShape::Uploaded);
        let hazards = worker.bundle_file(&project, "Visuals/Hazards").unwrap();
        let units = worker.bundle_file(&project, "Models/Units").unwrap();
        assert_eq!(hazards.file_name().unwrap(), "asset-1-v3.rbxm");
        assert_eq!(units.file_name().unwrap(), "asset-2-v7.rbxm");
        assert_eq!(worker.bundle_file(&other_project, "Visuals/Hazards").unwrap(), hazards, "one file for every checkout pinning the version");
        assert_eq!(Manifest::read(&project).unwrap().uri("Visuals/Hazards").as_deref(), Some("rbxassetid://1?version=3"));
        assert!(worker.cached(&project, "Visuals/Hazards").is_none(), "not written yet");
        // (the children of the bundle's instance, as the worker's `bundle` command wrote them)
        let entry = Manifest::read(&project).unwrap().entry("Visuals/Hazards").to_string();
        let members = worker.directory().unwrap().join(format!("{}-{entry}.rbxm", bundle_digest(&project, "Visuals/Hazards")));
        std::fs::write(&members, b"children").unwrap();
        std::fs::write(converted_path(&members), b"plan").unwrap();
        assert!(worker.cached(&project, "Visuals/Hazards").is_none(), "the children's file is not the bundle");
        std::fs::write(&hazards, b"bundle").unwrap();
        assert_eq!(worker.cached(&project, "Visuals/Hazards").as_deref(), Some(hazards.as_path()));
        assert_eq!(worker.bundle(&project, "Visuals/Hazards").unwrap(), hazards, "a current file is used without the worker");
        assert!(!members.exists() && !converted_path(&members).exists(), "the children's file and its plan went");

        let catalog = worker.directory().unwrap().join(format!("catalog-{}.json", short_digest(&serde_json::to_string(&json!([project])).unwrap())));
        std::fs::write(&catalog, json!({ "manifest": Manifest::read(&project).unwrap().digest, "bundles": ["Models/Units", "Visuals/Hazards"] }).to_string()).unwrap();
        assert_eq!(worker.catalog(&project).unwrap(), ["Models/Units", "Visuals/Hazards"]);

        write_manifest(&project, &[("Visuals/Hazards", 1, 4), ("Models/Units", 2, 7)]);
        let mut worker = AssetWorker::new(&repo, true);
        assert_ne!(worker.bundle_file(&project, "Visuals/Hazards").unwrap(), hazards, "a new version is another file");
        assert_eq!(worker.bundle_file(&project, "Models/Units").unwrap(), units, "the other bundles keep theirs");
        assert!(worker.cached(&project, "Visuals/Hazards").is_none());
        assert_eq!(worker.cached(&other_project, "Visuals/Hazards").as_deref(), Some(hazards.as_path()), "a checkout pinning the old version keeps it");
        let _ = std::fs::remove_dir_all(&project);
        let _ = std::fs::remove_dir_all(&other_project);
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A host's catalog cache is keyed by the project path as the host passed it, relative or not, and a cached catalog
    /// needs no worker.
    #[test]
    fn a_host_reads_a_cached_catalog_for_a_relative_project_without_a_worker() {
        let repo = scratch("catalog-host");
        let project = PathBuf::from(".cache").join(repo.file_name().unwrap()).join("project");
        write_manifest(&project, &[("Models/Props", 1, 2)]);
        let mut worker = AssetWorker::new(&repo, true);
        let directory = repo.join("model-bundles");
        std::fs::create_dir_all(&directory).unwrap();
        worker.directory = Some(directory.clone());
        // the cache file a host's earlier run wrote, named by the relative project path
        let key = short_digest(&serde_json::to_string(&json!([project])).unwrap());
        let catalog = directory.join(format!("catalog-{key}.json"));
        let cached = json!({ "manifest": Manifest::read(&project).unwrap().digest, "bundles": ["Models/Props"] });
        std::fs::write(&catalog, cached.to_string()).unwrap();

        assert_eq!(worker.catalog(&project).unwrap(), ["Models/Props"]);
        assert!(worker.worker.is_none(), "a cached catalog must not start a worker");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1, "no second cache file under another key");
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
        let _ = std::fs::remove_dir_all(repo);
    }

    /// A kept plan goes once its bundle file changes or is gone; one whose file holds stays.
    #[test]
    fn kept_plans_of_changed_files_are_dropped() {
        use rbx_dom_weak::InstanceBuilder;
        let directory = scratch("kept");
        let reflection = crate::Reflection::shared().unwrap();
        let dom = WeakDom::new(InstanceBuilder::new("DataModel").with_child(InstanceBuilder::new("Part")));
        keep_bundles();
        let (kept, changed) = (directory.join("kept.rbxm"), directory.join("changed.rbxm"));
        for file in [&kept, &changed] {
            std::fs::write(file, b"bundle").unwrap();
            keep(file, Arc::new(ModelPlan::new(&reflection, &dom, dom.root().children())));
        }
        std::fs::write(&changed, b"a newer bundle").unwrap();
        forget_stale_bundles();
        assert!(kept_plan(&kept).is_some(), "unchanged");
        assert!(kept_plan(&changed).is_none(), "changed");
        std::fs::remove_file(&kept).unwrap();
        forget_stale_bundles();
        assert!(kept_plan(&kept).is_none(), "gone");
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// Each scene decodes ahead what its own last run imported: one that imported nothing decodes nothing
    /// (its empty list is kept), and a scene's first run guesses what the mount's last run imported.
    #[test]
    fn a_scene_decodes_ahead_what_its_last_run_imported() {
        use crate::Options;
        let repo = scratch("scenes");
        let project = repo.join("project");
        let prefixes = vec!["Models".to_string()];
        let engine = Engine::new(Options::default()).unwrap();
        let run = |scene: &str, imported: &[&str]| -> Vec<String> {
            let (recent, lists) = recent_lists(&repo, &project, "ReplicatedStorage.Bundles", &prefixes, Some(scene));
            let decoded = ahead(&recent, &lists).cloned().unwrap_or_default();
            engine.state.borrow_mut().project.model_assets = ModelAssets { recent, scene: lists, imported: imported.iter().map(|key| key.to_string()).collect(), ..Default::default() };
            remember(&engine);
            decoded
        };
        assert!(run("hud", &["Models/A", "Models/B"]).is_empty(), "nothing ran before");
        assert_eq!(run("rigs", &[]), ["Models/A", "Models/B"], "a first run guesses the mount's last run");
        assert!(run("rigs", &[]).is_empty(), "the scene imported nothing last time");
        assert_eq!(run("hud", &["Models/B"]), ["Models/A", "Models/B"]);
        assert_eq!(run("hud", &["Models/B"]), ["Models/B"]);
        assert_eq!(run("lobby", &[]), ["Models/B"], "the mount's last run imported B");
        let (one, other) = (recent_file(&repo, &project, "M", &prefixes, Some("a")), recent_file(&repo, &project, "M", &prefixes, Some("b")));
        assert!(one.is_some() && one != other && one != recent_file(&repo, &project, "M", &prefixes, None));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Bundle files decoded and converted ahead are taken by the imports that need them; a bundle
    /// nobody queued is the caller's to decode.
    #[test]
    fn bundles_decode_ahead() {
        use rbx_dom_weak::InstanceBuilder;
        let directory = scratch("decoding");
        let mut files = Vec::new();
        for index in 0..6 {
            let dom = WeakDom::new(InstanceBuilder::new("DataModel").with_child(InstanceBuilder::new("Part").with_name(format!("Part{index}"))));
            let mut bytes = Vec::new();
            rbx_binary::to_writer(&mut bytes, &dom, dom.root().children()).unwrap();
            let file = directory.join(format!("{index}.rbxm"));
            std::fs::write(&file, bytes).unwrap();
            files.push((format!("Models/{index}"), file));
        }
        let reflection = crate::Reflection::shared().unwrap();
        let decoding = Decoding::start(files.clone(), reflection.clone()).expect("decoding");
        for (index, (key, file)) in files.iter().enumerate().rev() {
            match decoding.take(key) {
                Some((path, Ok((plan, _)))) => {
                    assert_eq!(&path, file);
                    let names: Vec<&[u8]> = plan.root_names().collect();
                    assert_eq!(names, [format!("Part{index}").as_bytes()]);
                }
                Some((_, Err(error))) => panic!("{error}"),
                // not started yet: the import decodes it
                None => {}
            }
            assert!(decoding.take(key).is_none(), "taken once");
        }
        assert!(decoding.take("Models/Other").is_none());
        assert!(Decoding::start(Vec::new(), reflection).is_none());
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// `REE_CONVERSION_DIGEST` included from `OUT_DIR/conversion_digest.rs` matches `build.rs`'s
    /// FNV-1a digest over `INPUTS` and keys `<bundle>.plan` identically.
    #[test]
    fn conversion_digest_matches_build_script_and_keys_plans() {
        fn walk(path: &Path, out: &mut Vec<PathBuf>) {
            if path.is_dir() {
                let mut entries: Vec<PathBuf> = std::fs::read_dir(path).map(|read| read.flatten().map(|entry| entry.path()).collect()).unwrap_or_default();
                crate::sort::ord(&mut entries);
                for entry in entries {
                    walk(&entry, out);
                }
            } else if path.is_file() {
                out.push(path.to_path_buf());
            }
        }
        fn fnv(basis: u64, bytes: impl Iterator<Item = u8>) -> u64 {
            bytes.fold(basis, |hash, byte| (hash ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3))
        }

        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let source = std::fs::read_to_string(root.join("build.rs")).unwrap();
        let block = source.split("const INPUTS: &[&str] = &[").nth(1).unwrap().split("];").next().unwrap();
        let inputs: Vec<&str> = block.lines().filter_map(|line| line.trim().strip_prefix('"').and_then(|rest| rest.strip_suffix("\","))).collect();
        assert!(!inputs.is_empty());

        let mut list = Vec::new();
        for input in inputs {
            walk(&root.join(input), &mut list);
        }
        let mut material = Vec::new();
        for file in &list {
            let relative = file.strip_prefix(root).unwrap_or(file).to_string_lossy().replace('\\', "/");
            let bytes = std::fs::read(file).unwrap_or_default();
            material.extend_from_slice(relative.as_bytes());
            material.push(0);
            material.extend(bytes.iter().copied().filter(|&byte| byte != b'\r'));
            material.push(0);
        }
        let low = fnv(0xcbf2_9ce4_8422_2325, material.iter().copied());
        let high = fnv(0x6c62_272e_07bb_0142, material.iter().copied().rev());
        let expected = format!("{high:016x}{low:016x}");

        let actual = conversion_digest::get();
        assert_eq!(actual.len(), 32);
        assert!(actual.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(actual, expected);

        let directory = scratch("digest-key");
        let file = directory.join("bundle.rbxm");
        std::fs::write(&file, b"payload").unwrap();
        let stamp = file_stamp(&file).unwrap();
        assert_eq!(converted_key(&file).unwrap(), format!("conversion {expected}|{}|{}", stamp.len, stamp.modified).into_bytes());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn worker_args_parser_handles_subcommands_quotes_and_errors() {
        assert_eq!(parse_worker_args("viewport-worker").unwrap(), vec!["viewport-worker"]);
        assert_eq!(parse_worker_args("  viewport-worker   --refresh  ").unwrap(), vec!["viewport-worker", "--refresh"]);
        // Windows command-line backslash rules inside "...": backslashes stay literal unless immediately
        // before `"`, preserving UNC paths and allowing doubled trailing backslashes; `'...'` is verbatim.
        assert_eq!(
            parse_worker_args(r#"worker.mjs --dir "C:\my cache\dir" 'two words' "a\"b\\c" "a\\\"b""#).unwrap(),
            vec!["worker.mjs", "--dir", r"C:\my cache\dir", "two words", r#"a"b\\c"#, r#"a\"b"#]
        );
        assert_eq!(
            parse_worker_args(r#""\\nas\My Tools\w.mjs" "C:\my dir\\" 'C:\my dir\' '\\nas\My Tools\w.mjs'"#).unwrap(),
            vec![r"\\nas\My Tools\w.mjs", r"C:\my dir\", r"C:\my dir\", r"\\nas\My Tools\w.mjs"]
        );
        assert!(parse_worker_args("   ").unwrap().is_empty());
        assert!(parse_worker_args(r#""unclosed"#).unwrap_err().contains("unclosed \" quote"));
        let trailing_slash_err = parse_worker_args(r#""C:\my dir\""#).unwrap_err();
        assert!(trailing_slash_err.contains("unclosed \" quote"), "{trailing_slash_err}");
        assert!(trailing_slash_err.contains("single quotes"), "{trailing_slash_err}");
        assert!(parse_worker_args("'unclosed").unwrap_err().contains("unclosed ' quote"));
    }

    #[test]
    fn standalone_missing_worker_error_explains_reason_and_remedy() {
        let exe = PathBuf::from(r"C:\tools\ree.exe");
        let standalone_msg = format_worker_not_named(Some(&[exe]));
        assert!(standalone_msg.contains("standalone mode"), "{standalone_msg}");
        assert!(standalone_msg.contains("Cargo.toml + Cargo.lock"), "{standalone_msg}");
        assert!(standalone_msg.contains(r"C:\tools\ree.exe"), "{standalone_msg}");
        assert!(standalone_msg.contains("set REE_ASSET_WORKER"), "{standalone_msg}");
        assert!(standalone_msg.contains("REE_ASSET_WORKER_ARGS"), "{standalone_msg}");
        assert!(standalone_msg.contains("state dir"), "{standalone_msg}");
        assert!(standalone_msg.contains("checkout"), "{standalone_msg}");

        let plain_msg = format_worker_not_named(None);
        assert!(plain_msg.contains("set REE_ASSET_WORKER"), "{plain_msg}");
        assert!(plain_msg.contains("REE_ASSET_WORKER_ARGS"), "{plain_msg}");
        assert!(!plain_msg.contains("standalone mode"), "{plain_msg}");
    }

}

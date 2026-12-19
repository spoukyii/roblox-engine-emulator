//! The instance arena: generational ids, class, name, parent, ordered children, properties by
//! interned name, attributes, tags, flags and change versions. Pure data and tree queries; the
//! script-visible semantics (signals, hooks, errors) live in `engine::instance`.

use std::rc::Rc;

use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    reflection::{ClassId, K, NameId, Reflection},
    signal::SignalId,
    value::{Str, Value},
};

/// A generational instance handle. `index` addresses the arena slot; `generation` guards a
/// reused slot: `lua::raw::collect` frees unreachable parentless instances (their slot's
/// generation is bumped and the slot reused), so `Dom::get` of a stale id is `None`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct InstanceId {
    pub index: u32,
    pub generation: u32,
}

/// The serials of the instances [`Dom::create_starting`] makes start here, past any the run's own numbering reaches.
pub const STARTING_SERIALS: u32 = 1 << 31;

pub mod flags {
    pub const DESTROYED: u16 = 1;
    pub const PARENT_LOCKED: u16 = 1 << 1;
    /// Made by a script (Instance.new): never stands for a Studio-only instance of the place
    pub const SCRIPT_CREATED: u16 = 1 << 2;
    /// A Studio-only placeholder from the place's hierarchy snapshot
    pub const STUDIO_ONLY: u16 = 1 << 3;
    /// Studio-only children were added (Hooks.Materialize ran)
    pub const MATERIALIZED: u16 = 1 << 4;
    /// A Rojo JSON module: `require` returns the decoded file
    pub const JSON_MODULE: u16 = 1 << 5;
    /// An instance reference was stored among its properties at some point (set by every write
    /// path, never cleared): the instance collector looks for references only in these
    pub const HOLDS_REFS: u16 = 1 << 6;
    /// Made from a model plan imported lazily (project::LazyImport): its subtree is made as it is
    /// looked at
    pub const LAZY_REGION: u16 = 1 << 7;
    /// Its plan children are not made yet (they are made before anything lists or finds them)
    pub const LAZY_PENDING: u16 = 1 << 8;
    /// A lazily imported plan's roots are below it (a bundle folder or one of its ancestors), or a manifest bundle waits at it
    /// or below it (project::model_assets `mark_above`: a move into a world imports it first)
    pub const LAZY_ABOVE: u16 = 1 << 9;
    /// Stands where a manifest bundle's root goes and is not that root yet: it becomes it (class,
    /// properties, attributes, tags) before a script finds, tests, touches or looks inside it
    /// (project::model_assets::reveal)
    pub const BUNDLE_ROOT: u16 = 1 << 10;
    /// A loopback run's server instance inside the replicated containers (src/loopback/replicate.rs): its changes go to the
    /// client
    pub const REPLICATED: u16 = 1 << 11;
    /// The loopback client has (or is sent) a copy of it
    pub const SENT: u16 = 1 << 12;
    /// It left the replicated containers after it was sent: what it holds is sent again when it comes back
    pub const STALE: u16 = 1 << 13;
    /// The spatial index holds it (world/broadphase.rs): its writes go into [`super::Watch`]'s log
    pub const INDEXED: u16 = 1 << 14;
    /// In [`super::Watch::written`] until the index takes the log
    pub const LOGGED: u16 = 1 << 15;
}

/// Signals created for an instance (events by name, property / attribute change signals).
#[derive(Default, Debug)]
pub struct InstanceSignals {
    pub events: Vec<(NameId, SignalId)>,
    pub properties: Vec<(NameId, SignalId)>,
    pub attributes: Vec<(Str, SignalId)>,
    /// An Actor's message topics (lua/actors.rs)
    pub messages: Vec<(Str, SignalId)>,
    /// GetStyledPropertyChangedSignal's, in the order they were made (styles/resolve.rs fires them in it)
    pub styled: Vec<(NameId, SignalId)>,
}

impl InstanceSignals {
    pub fn event(&self, name: NameId) -> Option<SignalId> {
        self.events.iter().find(|(n, _)| *n == name).map(|(_, s)| *s)
    }

    pub fn property(&self, name: NameId) -> Option<SignalId> {
        self.properties.iter().find(|(n, _)| *n == name).map(|(_, s)| *s)
    }

    pub fn attribute(&self, name: &[u8]) -> Option<SignalId> {
        self.attributes.iter().find(|(n, _)| n.as_bytes() == name).map(|(_, s)| *s)
    }

    pub fn message(&self, topic: &[u8]) -> Option<SignalId> {
        self.messages.iter().find(|(n, _)| n.as_bytes() == topic).map(|(_, s)| *s)
    }

    pub fn all(&self) -> impl Iterator<Item = SignalId> + '_ {
        self.events
            .iter()
            .map(|(_, s)| *s)
            .chain(self.properties.iter().map(|(_, s)| *s))
            .chain(self.attributes.iter().map(|(_, s)| *s))
            .chain(self.messages.iter().map(|(_, s)| *s))
            .chain(self.styled.iter().map(|(_, s)| *s))
    }
}

/// Where a mounted instance sits in the place's Studio hierarchy snapshot (project.luau
/// StudioNodeOf: cached per instance).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StudioNode {
    #[default]
    Unknown,
    None,
    Node(u32),
}

#[derive(Debug)]
pub struct Instance {
    pub class: ClassId,
    /// Creation serial (the Luau runtime's State.Id): the exported node id
    pub serial: u32,
    /// Effective name (RawGet(Name)): the stored Name, else the class's recorded default
    pub name: Str,
    pub parent: Option<InstanceId>,
    pub children: Children,
    /// Its place in its parent's [`Children`]
    place: u32,
    /// Explicitly stored properties, sorted by name; `Value::Nil` is a stored nil
    pub props: Props,
    pub flags: u16,
    /// Where it sits in the place's Studio hierarchy snapshot ([`Instance::studio_node`]), in four bytes
    studio: u32,
    /// Bumped on every own property / attribute / tag change
    pub version: u32,
    /// Bumped when the child list changes
    pub child_version: u32,
    /// What few instances have ([`Cold`]: attributes, tags, a script's source, signals, callbacks, what a model file
    /// held that the engine does not model), in a block of its own once an instance has any of it
    cold: Option<Box<Cold>>,
}

/// The parts of an instance most instances never have: a map's parts, a list's rows and a model's welds have no
/// attributes, tags, source, signals or callbacks, and held 64 bytes of empty places for them each. They are one pointer
/// in the instance ([`Instance::cold`], [`Instance::cold_mut`]); an instance that has any holds them in a block of these
/// 64 bytes, made when the first of them is written.
#[derive(Default, Debug)]
pub struct Cold {
    /// Attributes in insertion order (AttributeOrder)
    pub attributes: Attributes,
    /// Tags in the order they were added; a tag given other than through `instance::add_tag` is
    /// recorded with `services::note_tag`
    pub tags: ThinVec<Str>,
    /// Where a script's or module's source comes from (none for every other instance)
    pub script: Option<Box<ScriptSource>>,
    pub signals: Option<Box<InstanceSignals>>,
    /// Callback members assigned by scripts (OnInvoke, OnClientInvoke, ...)
    pub callbacks: ThinVec<(NameId, mlua::Value)>,
    /// Properties a model file held that the engine does not model (a MeshPart's physics data, ...),
    /// kept as read so the instance can be written back out (engine::record)
    pub unmodeled: Option<crate::project::Unmodeled>,
}

/// What an instance with no [`Cold`] block reads: nothing of each. (It holds no reference count, no Luau value and
/// nothing that changes, so every thread reads the one.)
struct NoCold(Cold);
unsafe impl Sync for NoCold {}
static NO_COLD: NoCold = NoCold(Cold { attributes: Attributes::Own(ThinVec(None)), tags: ThinVec(None), script: None, signals: None, callbacks: ThinVec(None), unmodeled: None });

const STUDIO_UNKNOWN: u32 = u32::MAX;
const STUDIO_NONE: u32 = u32::MAX - 1;

impl Instance {
    /// Its rarely held parts, to read: an instance without any reads empty ones.
    #[inline]
    pub fn cold(&self) -> &Cold {
        match &self.cold {
            Some(cold) => cold,
            None => &NO_COLD.0,
        }
    }

    /// Its rarely held parts, to write: their block is made now if the instance had none.
    #[inline]
    pub fn cold_mut(&mut self) -> &mut Cold {
        self.cold.get_or_insert_with(Default::default)
    }

    /// Whether it holds a block of rarely held parts
    #[inline]
    pub fn has_cold(&self) -> bool {
        self.cold.is_some()
    }

    /// Gives it these attributes. (This and the setters below make no block to hold nothing: a copy of an instance
    /// that has none of the rarely held parts has no block either.)
    pub fn set_attributes(&mut self, attributes: Attributes) {
        if self.cold.is_some() || !matches!(&attributes, Attributes::Own(own) if own.is_empty()) {
            self.cold_mut().attributes = attributes;
        }
    }

    pub fn set_tags(&mut self, tags: ThinVec<Str>) {
        if self.cold.is_some() || !tags.is_empty() {
            self.cold_mut().tags = tags;
        }
    }

    pub fn set_script(&mut self, script: Option<Box<ScriptSource>>) {
        if self.cold.is_some() || script.is_some() {
            self.cold_mut().script = script;
        }
    }

    pub fn set_callbacks(&mut self, callbacks: ThinVec<(NameId, mlua::Value)>) {
        if self.cold.is_some() || !callbacks.is_empty() {
            self.cold_mut().callbacks = callbacks;
        }
    }

    pub fn set_unmodeled(&mut self, unmodeled: Option<crate::project::Unmodeled>) {
        if self.cold.is_some() || unmodeled.is_some() {
            self.cold_mut().unmodeled = unmodeled;
        }
    }

    /// Where it sits in the place's Studio hierarchy snapshot
    #[inline]
    pub fn studio_node(&self) -> StudioNode {
        match self.studio {
            STUDIO_UNKNOWN => StudioNode::Unknown,
            STUDIO_NONE => StudioNode::None,
            node => StudioNode::Node(node),
        }
    }

    #[inline]
    pub fn set_studio_node(&mut self, node: StudioNode) {
        self.studio = match node {
            StudioNode::Unknown => STUDIO_UNKNOWN,
            StudioNode::None => STUDIO_NONE,
            StudioNode::Node(node) => {
                debug_assert!(node < STUDIO_NONE, "a snapshot has no such node");
                node
            }
        };
    }
}

/// An instance's children in their order, the order GetChildren lists them in, which is the order a playing client keeps them in
/// (Studio 0.747, a client and a server alike, every container: tools/parity/probes/child_order.luau). A client appends a child
/// it is given and takes one out as [`Children::take`] does: a last child is dropped, a list of [`CLIENT_KEEPS_ORDER`] or fewer
/// closes the gap, and a longer one moves its last child into the taken one's place. So once a child goes from the middle of a
/// long list its last child lists in its place (GetChildren, GetDescendants, FindFirstChild among children of one name,
/// ClearAllChildren's and Destroy's order, a Clone's), and taking out a child costs the same host time wherever it is and
/// however many children there are, as each child knows its place ([`Instance::place`]). (The dom once looked through the list
/// for the child and closed the gap: moving a million folders out of one, one by one, took 118 s.)
#[derive(Debug, Default)]
pub struct Children {
    slots: Vec<InstanceId>,
}

/// The longest child list a client closes the gap in when it takes a child out: of 20 the order stays, of 21 the last child takes
/// the place ([`Children`])
const CLIENT_KEEPS_ORDER: usize = 20;

impl Children {
    #[inline]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The children in order.
    #[inline]
    pub fn iter(&self) -> std::slice::Iter<'_, InstanceId> {
        self.slots.iter()
    }

    #[inline]
    pub fn first(&self) -> Option<&InstanceId> {
        self.slots.first()
    }

    #[inline]
    pub fn last(&self) -> Option<&InstanceId> {
        self.slots.last()
    }

    pub fn to_vec(&self) -> Vec<InstanceId> {
        self.slots.clone()
    }

    /// The children in order, as a slice.
    #[inline]
    pub fn slice(&self) -> &[InstanceId] {
        &self.slots
    }

    /// Appends the children to `out` (a walk's stack), in order.
    #[inline]
    pub fn copy_to(&self, out: &mut Vec<InstanceId>) {
        out.extend_from_slice(&self.slots);
    }

    pub fn capacity(&self) -> usize {
        self.slots.capacity()
    }

    /// Takes out the child at `place` as a client does: the last dropped, a gap closed in a list of [`CLIENT_KEEPS_ORDER`] or fewer,
    /// else the last child moved into the place. The children whose places changed are those from `place` on: all of them for a
    /// closed gap, the one moved in otherwise.
    fn take(&mut self, place: usize) -> std::ops::Range<usize> {
        let len = self.slots.len();
        if place + 1 == len {
            self.slots.pop();
            place..place
        } else if len <= CLIENT_KEEPS_ORDER {
            self.slots.remove(place);
            place..len - 1
        } else {
            self.slots.swap_remove(place);
            place..place + 1
        }
    }
}

impl<'a> IntoIterator for &'a Children {
    type Item = &'a InstanceId;
    type IntoIter = std::slice::Iter<'a, InstanceId>;

    #[inline]
    fn into_iter(self) -> std::slice::Iter<'a, InstanceId> {
        self.slots.iter()
    }
}

/// A script's source, the file it is read from and the stand-in package it comes from ([`Instance::script`]).
#[derive(Clone, Debug, Default)]
pub struct ScriptSource {
    /// Script source (ModuleScript / Script) when held in memory
    pub source: Option<Rc<[u8]>>,
    /// First-read source bytes borrowed from the process cache (zero-copy `Arc` clone that pins the
    /// module's initial file text across `.Source`, `Clone()`, and Actor VMs without copying into `Rc`)
    pub pinned_source: Option<std::sync::Arc<[u8]>>,
    /// The module's file as its first require found it, when its content's bytecode was at hand: the text is pinned
    /// as [`ScriptSource::pinned_source`] pins it, held with the file's name ([`crate::files::FileText`]). A batch,
    /// whose files stay as they are, pins the file unread and reads the text only when something asks for it
    /// (`.Source`, a profile's listing, a second compile); the text is then checked against the content the bytecode
    /// was compiled from and never another's.
    pub pinned_file: Option<std::sync::Arc<crate::files::FileText>>,
    /// The pinned text's hash, when its read took one (lua/modules.rs `text_hash`): a later VM of the engine that compiles
    /// the text matches it by this, without hashing it again
    pub pinned_hash: Option<u64>,
    /// File the source is read from (project scripts, JSON modules)
    pub source_path: Option<Rc<str>>,
    /// Offline stand-in package file this module's source comes from
    pub stand_in: Option<Rc<str>>,
}

impl Instance {
    /// Its source when held in memory.
    #[inline]
    pub fn source(&self) -> Option<&Rc<[u8]>> {
        self.cold().script.as_ref()?.source.as_ref()
    }

    /// Its first-read borrowed source bytes kept from the process cache: held, or read now from the file a require
    /// pinned without reading it ([`ScriptSource::pinned_file`]). Only ever the text the require loaded: None when
    /// the file cannot be read or holds another content by now ([`crate::files::FileText::bytes`]).
    #[inline]
    pub fn pinned_source(&self) -> Option<&std::sync::Arc<[u8]>> {
        let script = self.cold().script.as_ref()?;
        match &script.pinned_source {
            Some(source) => Some(source),
            None => script.pinned_file.as_ref()?.bytes(),
        }
    }

    /// The file a require pinned as its source without reading it, when it did.
    #[inline]
    pub fn pinned_file(&self) -> Option<&std::sync::Arc<crate::files::FileText>> {
        self.cold().script.as_ref()?.pinned_file.as_ref()
    }

    /// Its pinned source's hash, when the read that pinned it took one.
    #[inline]
    pub fn pinned_hash(&self) -> Option<u64> {
        self.cold().script.as_ref()?.pinned_hash
    }

    /// The file its source is read from.
    #[inline]
    pub fn source_path(&self) -> Option<&Rc<str>> {
        self.cold().script.as_ref()?.source_path.as_ref()
    }

    /// The stand-in package file its source comes from.
    #[inline]
    pub fn stand_in(&self) -> Option<&Rc<str>> {
        self.cold().script.as_ref()?.stand_in.as_ref()
    }

    /// Its [`ScriptSource`], made when it has none, to change.
    pub fn script_mut(&mut self) -> &mut ScriptSource {
        self.cold_mut().script.get_or_insert_with(Default::default)
    }

    pub fn set_source(&mut self, source: Option<Rc<[u8]>>) {
        if source.is_some() || self.cold().script.is_some() {
            let script = self.script_mut();
            script.source = source;
            script.pinned_source = None;
            script.pinned_file = None;
            script.pinned_hash = None;
        }
    }

    pub fn set_pinned_source(&mut self, source: Option<std::sync::Arc<[u8]>>) {
        if source.is_some() || self.cold().script.is_some() {
            let script = self.script_mut();
            script.pinned_source = source;
            script.pinned_file = None;
            script.pinned_hash = None;
        }
    }

    /// Pins the file a require loaded from stored bytecode as the script's source, its text not read
    /// ([`ScriptSource::pinned_file`]).
    pub fn set_pinned_file(&mut self, file: Option<std::sync::Arc<crate::files::FileText>>) {
        if file.is_some() || self.cold().script.is_some() {
            let script = self.script_mut();
            script.pinned_source = None;
            script.pinned_file = file;
            script.pinned_hash = None;
        }
    }

    /// Keeps the hash of the source pinned now ([`Instance::set_pinned_source`] and [`Instance::set_pinned_file`] forget
    /// it with the text it was of)
    pub fn set_pinned_hash(&mut self, hash: Option<u64>) {
        if let Some(script) = self.cold.as_mut().and_then(|cold| cold.script.as_mut()).filter(|script| script.pinned_source.is_some() || script.pinned_file.is_some()) {
            script.pinned_hash = hash;
        }
    }

    pub fn set_source_path(&mut self, path: Option<Rc<str>>) {
        if path.is_some() || self.cold().script.is_some() {
            self.script_mut().source_path = path;
        }
    }

    pub fn set_stand_in(&mut self, stand_in: Option<Rc<str>>) {
        if stand_in.is_some() || self.cold().script.is_some() {
            self.script_mut().stand_in = stand_in;
        }
    }

    #[inline]
    pub fn has(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }

    #[inline]
    pub fn set_flag(&mut self, flag: u16, on: bool) {
        if on {
            self.flags |= flag;
        } else {
            self.flags &= !flag;
        }
    }

    /// The explicitly stored value of a property (`Some(Value::Nil)` for a stored nil).
    #[inline]
    pub fn stored(&self, name: NameId) -> Option<&Value> {
        self.props.get(name)
    }

    /// Stores a property value; returns the previously stored one.
    pub fn store(&mut self, name: NameId, value: Value) -> Option<Value> {
        if value.references_instance() {
            self.flags |= flags::HOLDS_REFS;
        }
        let props = self.props.own_mut();
        match props.binary_search_by_key(&name, |(n, _)| *n) {
            Ok(index) => Some(std::mem::replace(&mut props[index].1, value)),
            Err(index) => {
                props.insert(index, (name, value));
                None
            }
        }
    }

    pub fn unstore(&mut self, name: NameId) -> Option<Value> {
        self.props.get(name)?;
        let props = self.props.own_mut();
        match props.binary_search_by_key(&name, |(n, _)| *n) {
            Ok(index) => Some(props.remove(index).1),
            Err(_) => None,
        }
    }

    pub fn attribute(&self, name: &[u8]) -> Option<&Value> {
        self.cold().attributes.get(name)
    }

    pub fn callback(&self, name: NameId) -> Option<&mlua::Value> {
        self.cold().callbacks.iter().find(|(n, _)| *n == name).map(|(_, v)| v)
    }
}

/// An instance's explicitly stored properties, sorted by name: its own, or, for an instance made of a
/// lazily imported model plan's node and its unchanged copies, the node's, read through the import
/// ([`crate::project::PlanProps`]) until the first write copies them (a bundle's made instances held a
/// vector of ~15-25 values each: ~0.44 GB for the 581k instances the mesh effects scene walks).
pub enum Props {
    Own(Vec<(NameId, Value)>),
    Plan(Rc<crate::project::PlanProps>, u32),
}

impl Default for Props {
    fn default() -> Self {
        Props::Own(Vec::new())
    }
}

impl From<Vec<(NameId, Value)>> for Props {
    fn from(props: Vec<(NameId, Value)>) -> Self {
        Props::Own(props)
    }
}

impl std::fmt::Debug for Props {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl Props {
    /// The stored value of property `name`.
    #[inline]
    pub fn get(&self, name: NameId) -> Option<&Value> {
        match self {
            Props::Own(props) => props.binary_search_by_key(&name, |(n, _)| *n).ok().map(|index| &props[index].1),
            Props::Plan(table, node) => table.get(*node, name),
        }
    }

    /// (name, value) of each, sorted by name.
    pub fn iter(&self) -> PropsIter<'_> {
        match self {
            Props::Own(props) => PropsIter::Own(props.iter()),
            Props::Plan(table, node) => PropsIter::Plan(table.iter(*node)),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Props::Own(props) => props.len(),
            Props::Plan(..) => self.iter().count(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The values this instance holds a vector of (none while they are read through a plan).
    pub fn capacity(&self) -> usize {
        match self {
            Props::Own(props) => props.capacity(),
            Props::Plan(..) => 0,
        }
    }

    /// The properties as a vector of its own, to change (a plan node's are copied first).
    pub fn own_mut(&mut self) -> &mut Vec<(NameId, Value)> {
        if let Props::Plan(..) = self {
            let own: Vec<(NameId, Value)> = self.iter().map(|(name, value)| (name, value.clone())).collect();
            *self = Props::Own(own);
        }
        match self {
            Props::Own(props) => props,
            Props::Plan(..) => unreachable!(),
        }
    }

    /// What a copy of the instance stores: every property but `skip` (a plan node's are shared on).
    pub fn copied_without(&self, skip: NameId) -> Props {
        match self {
            Props::Plan(table, node) if self.get(skip).is_none() => Props::Plan(table.clone(), *node),
            _ => Props::Own(self.iter().filter(|(name, _)| *name != skip).map(|(name, value)| (name, value.clone())).collect()),
        }
    }
}

impl<'a> IntoIterator for &'a Props {
    type Item = (NameId, &'a Value);
    type IntoIter = PropsIter<'a>;

    fn into_iter(self) -> PropsIter<'a> {
        self.iter()
    }
}

/// [`Props::iter`]
pub enum PropsIter<'a> {
    Own(std::slice::Iter<'a, (NameId, Value)>),
    Plan(crate::project::PlanPropsIter<'a>),
}

impl<'a> Iterator for PropsIter<'a> {
    type Item = (NameId, &'a Value);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            PropsIter::Own(iter) => iter.next().map(|(name, value)| (*name, value)),
            PropsIter::Plan(iter) => iter.next(),
        }
    }
}

/// A vector that is one pointer while empty (most instances have no tags or callbacks): 8 bytes in
/// the instance instead of 24, and a block of its own only once it holds something.
pub struct ThinVec<T>(Option<Box<Vec<T>>>);

impl<T> ThinVec<T> {
    /// The vector, made when there is none, to change.
    pub fn vec_mut(&mut self) -> &mut Vec<T> {
        self.0.get_or_insert_with(Default::default)
    }

    pub fn push(&mut self, item: T) {
        self.vec_mut().push(item);
    }

    pub fn remove(&mut self, index: usize) -> T {
        let item = self.vec_mut().remove(index);
        if self.0.as_ref().is_some_and(|items| items.is_empty()) {
            self.0 = None;
        }
        item
    }

    pub fn retain(&mut self, keep: impl FnMut(&T) -> bool) {
        if let Some(items) = &mut self.0 {
            items.retain(keep);
            if items.is_empty() {
                self.0 = None;
            }
        }
    }
}

impl<T> Default for ThinVec<T> {
    fn default() -> Self {
        ThinVec(None)
    }
}

impl<T> std::ops::Deref for ThinVec<T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        self.0.as_deref().map_or(&[], Vec::as_slice)
    }
}

impl<T> std::ops::DerefMut for ThinVec<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        self.0.as_deref_mut().map_or(&mut [], Vec::as_mut_slice)
    }
}

impl<T> From<Vec<T>> for ThinVec<T> {
    fn from(items: Vec<T>) -> Self {
        ThinVec((!items.is_empty()).then(|| Box::new(items)))
    }
}

impl<T: Clone> Clone for ThinVec<T> {
    fn clone(&self) -> Self {
        ThinVec(self.0.clone())
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for ThinVec<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T> IntoIterator for ThinVec<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.map(|items| *items).unwrap_or_default().into_iter()
    }
}

impl<'a, T> IntoIterator for &'a ThinVec<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// An instance's attributes in insertion order: its own, or, for an instance made of a lazily imported
/// plan node without instance attributes and its unchanged copies, the node's, made from the plan
/// when first read (`project::PlanProps::attributes`) and copied by the first change (a bundle's ~1.1M
/// attributes in the mesh effects scene were converted for every made instance, read or not).
pub enum Attributes {
    Own(ThinVec<(Str, Value)>),
    Plan(Rc<crate::project::PlanProps>, u32),
}

impl Default for Attributes {
    fn default() -> Self {
        Attributes::Own(ThinVec::default())
    }
}

impl From<Vec<(Str, Value)>> for Attributes {
    fn from(items: Vec<(Str, Value)>) -> Self {
        Attributes::Own(items.into())
    }
}

impl std::fmt::Debug for Attributes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl Attributes {
    /// The (name, value) pairs in insertion order.
    #[inline]
    pub fn as_slice(&self) -> &[(Str, Value)] {
        match self {
            Attributes::Own(items) => items,
            Attributes::Plan(table, node) => table.attributes(*node),
        }
    }

    pub fn iter(&self) -> std::slice::Iter<'_, (Str, Value)> {
        self.as_slice().iter()
    }

    pub fn get(&self, name: &[u8]) -> Option<&Value> {
        self.iter().find(|(n, _)| n.as_bytes() == name).map(|(_, v)| v)
    }

    pub fn len(&self) -> usize {
        match self {
            Attributes::Own(items) => items.len(),
            Attributes::Plan(table, node) => table.attribute_count(*node),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The attributes as a vector of its own, to change (a plan node's are copied first).
    pub fn own_mut(&mut self) -> &mut ThinVec<(Str, Value)> {
        if let Attributes::Plan(..) = self {
            *self = Attributes::Own(self.as_slice().to_vec().into());
        }
        match self {
            Attributes::Own(items) => items,
            Attributes::Plan(..) => unreachable!(),
        }
    }

    /// What a copy of the instance holds (a plan node's are shared on).
    pub fn copied(&self) -> Attributes {
        match self {
            Attributes::Own(items) => Attributes::Own(items.clone()),
            Attributes::Plan(table, node) => Attributes::Plan(table.clone(), *node),
        }
    }
}

impl<'a> IntoIterator for &'a Attributes {
    type Item = &'a (Str, Value);
    type IntoIter = std::slice::Iter<'a, (Str, Value)>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

struct Slot {
    generation: u32,
    instance: Option<Instance>,
    /// Where its instance is for a write's price ([`Dom::place_of`]), with the structure version that was worked out in
    place: std::cell::Cell<u64>,
    /// The shape epoch in which its subtree last changed shape ([`Dom::shape_mark`])
    shape: u32,
}

/// A slot's place not worked out yet ([`Dom::place_of`])
const PLACE_UNKNOWN: u64 = u64::MAX;

/// Per-class default values (Reflection.Default), computed when a class is first instantiated.
///
/// A class's defaults depend on the reflection alone, so the engines of one thread that use the process's shared
/// reflection ([`Reflection::shared`]: every engine but a host's with a dump of its own) share one table: a batch's or a
/// service's worker computes a class's defaults for its first job and reads them for every job after it, where each
/// engine decoded them again for the classes it made. (A thread's, not the process's: a value holds `Rc`s.)
#[derive(Default)]
pub struct Defaults {
    per_class: Vec<Option<Box<FxHashMap<NameId, Value>>>>,
    /// The thread's table for the shared reflection, once this one is bound to it ([`Defaults::ensure`])
    shared: Option<Rc<SharedDefaults>>,
    /// Set once this table was asked with another reflection than the one it was bound to: its own from then on
    own: bool,
    /// The reflection unique id that populated `per_class` when using private defaults.
    own_owner: Option<u64>,
}

/// A thread's class defaults for the process's shared reflection: each class's computed once, by the first engine of
/// the thread that makes one
struct SharedDefaults {
    /// The reflection these are the defaults of ([`Reflection::unique`]: the process's shared one)
    owner: u64,
    per_class: Box<[std::cell::OnceCell<Box<FxHashMap<NameId, Value>>>]>,
}

thread_local! {
    static SHARED_DEFAULTS: std::cell::RefCell<Option<Rc<SharedDefaults>>> = const { std::cell::RefCell::new(None) };
}

/// This thread's defaults table for `reflection`, when it is the process's shared reflection
fn shared_defaults(reflection: &Reflection) -> Option<Rc<SharedDefaults>> {
    let shared = Reflection::shared().ok()?;
    if !std::ptr::eq(&*shared, reflection) {
        return None;
    }
    SHARED_DEFAULTS.with(|table| {
        let mut table = table.borrow_mut();
        Some(table.get_or_insert_with(|| Rc::new(SharedDefaults { owner: reflection.unique(), per_class: (0..reflection.class_count()).map(|_| std::cell::OnceCell::new()).collect() })).clone())
    })
}

/// A class's defaults for a thread's shared table. In a process that keeps what it made between runs (a service's
/// worker) they are made in the long-lived heap, away from the pages of the run that happened to ask first. A one-shot
/// process makes them in the run's heap: a class with many properties has a table of a medium size, and a heap of its
/// own takes a whole 512 KB page for each such size (a recording committed 1 MiB more).
fn kept_defaults(reflection: &Reflection, class: ClassId) -> Box<FxHashMap<NameId, Value>> {
    if crate::lua::modules::keeping_between_runs() {
        crate::alloc::long_lived(|| Box::new(class_defaults(reflection, class)))
    } else {
        Box::new(class_defaults(reflection, class))
    }
}

/// A class's defaults table: Reflection.Default(Class, Name) for every name the class records or declares
fn class_defaults(reflection: &Reflection, class: ClassId) -> FxHashMap<NameId, Value> {
    let mut names: Vec<NameId> = Vec::new();
    let mut current = Some(class);
    while let Some(id) = current {
        let info = reflection.class(id);
        if let Some(raw) = &info.raw_defaults {
            names.extend(raw.keys().copied());
        }
        current = info.superclass;
    }
    names.extend(reflection.class(class).properties.keys().copied());
    crate::sort::ord(&mut names);
    names.dedup();
    let mut table = FxHashMap::default();
    for name in names {
        if let Some(value) = compute_default(reflection, class, name) {
            table.insert(name, value);
        }
    }
    table
}

impl Defaults {
    /// Reflection.Default(Class, Name) for every name the class records or declares.
    ///
    /// A table bound to the thread's shared one answers from it only for the reflection it is of. Asked with another
    /// (a host's own dump: its class ids name other classes, with other defaults), it lets go of the shared table and
    /// keeps its own from there on, instead of writing that reflection's defaults into the shared table's cells or
    /// reading the shared reflection's for its classes.
    pub fn ensure(&mut self, reflection: &Reflection, class: ClassId) {
        if self.shared.as_ref().is_some_and(|shared| shared.owner != reflection.unique()) {
            self.shared = None;
            self.own = true;
        }
        if let Some(shared) = &self.shared {
            if let Some(cell) = shared.per_class.get(class as usize) {
                cell.get_or_init(|| kept_defaults(reflection, class));
                return;
            }
        } else if self.per_class.is_empty() && !self.own {
            // (the first class this table is asked for: bound to the thread's shared table, or its own from here on)
            if let Some(shared) = shared_defaults(reflection).filter(|shared| (class as usize) < shared.per_class.len()) {
                shared.per_class[class as usize].get_or_init(|| kept_defaults(reflection, class));
                self.shared = Some(shared);
                return;
            }
        }
        if self.own_owner.is_some_and(|owner| owner != reflection.unique()) {
            self.per_class.clear();
        }
        self.own_owner = Some(reflection.unique());
        if self.per_class.len() < reflection.class_count() {
            self.per_class.resize_with(reflection.class_count(), || None);
        }
        if self.per_class[class as usize].is_none() {
            self.per_class[class as usize] = Some(Box::new(class_defaults(reflection, class)));
        }
    }

    #[inline]
    pub fn get(&self, class: ClassId, name: NameId) -> Option<&Value> {
        if let Some(shared) = &self.shared {
            if let Some(cell) = shared.per_class.get(class as usize) {
                return cell.get()?.get(&name);
            }
        }
        self.per_class.get(class as usize)?.as_ref()?.get(&name)
    }
}

/// A table bound to the thread's shared defaults answers a reflection of its own from a table of its own.
#[test]
fn a_defaults_table_is_shared_only_for_the_reflection_it_is_bound_to() {
    let shared = Reflection::shared().unwrap();
    let own = Reflection::load().unwrap();
    assert_ne!(shared.unique(), own.unique(), "every reflection has a number of its own");
    assert_ne!(own.unique(), Reflection::load().unwrap().unique());
    let part = shared.class_id("Part").unwrap();
    let name = K::Name as NameId;
    let mut defaults = Defaults::default();
    defaults.ensure(&shared, part);
    assert!(defaults.shared.is_some(), "bound to the thread's table for the shared reflection");
    let named = |defaults: &Defaults, class: ClassId, text: &str| matches!(defaults.get(class, name), Some(Value::String(found)) if found.as_bytes() == text.as_bytes());
    assert!(named(&defaults, part, "Part"));
    // the same table asked with another reflection: let go of the shared table, never written into it
    let folder = own.class_id("Folder").unwrap();
    let shared_cell_set = |class: ClassId| shared_defaults(&shared).unwrap().per_class[class as usize].get().is_some();
    let before = shared_cell_set(folder);
    defaults.ensure(&own, folder);
    assert!(defaults.shared.is_none() && defaults.own, "its own from here on");
    assert_eq!(shared_cell_set(folder), before, "the shared table's cell of that class id is not written with another reflection's defaults");
    assert!(named(&defaults, folder, "Folder"));
    // and it does not bind again
    defaults.ensure(&shared, part);
    assert!(defaults.shared.is_none());
    assert!(named(&defaults, part, "Part"));
}

/// Reflection.Default(Class, Name): what a new instance of `class` reads for `name` (`Reflection::default_value`).
pub(crate) fn compute_default(reflection: &Reflection, class: ClassId, name: NameId) -> Option<Value> {
    let info = reflection.class(class);
    let mut value = info
        .raw_defaults
        .as_ref()
        .and_then(|raw| raw.get(&name))
        .and_then(|raw| super::value::decode_default(reflection, raw));
    if value.is_none() {
        let mut ancestor = info.superclass;
        while let (Some(id), None) = (ancestor, &value) {
            let ancestor_info = reflection.class(id);
            if ancestor_info.raw_defaults.as_ref().is_some_and(|raw| raw.contains_key(&name)) {
                value = compute_default(reflection, id, name);
            }
            ancestor = ancestor_info.superclass;
        }
    }
    // (a class whose defaults record no Name is named after itself, not the empty string a string property's zero is:
    // Player, the services and the abstract classes)
    if value.is_none() && name == K::Name as NameId {
        return Some(Value::String(Str::from(&*info.name)));
    }
    if value.is_none() {
        if let Some(property) = reflection.class_property(class, name) {
            value = super::value::zero_value(
                reflection,
                property.script_type,
                &property.script_type_name,
                property.enum_type,
            );
        }
    }
    value
}

/// Unpinned instances remembered between collections (an engine without the Instance API's collector never drains
/// them)
const UNPINNED_CAP: usize = 1 << 16;

/// Whether a write of `value` equal to the value held leaves the held one ([`Dom::exchange`]): a number or a datatype of floats,
/// where an equal value can differ in the sign of a zero
#[inline]
fn keeps_held(value: &Value) -> bool {
    match value {
        Value::Number(_) | Value::UDim(_) | Value::UDim2(_) | Value::Vector2(_) | Value::Vector3(_) | Value::Color3(_) | Value::Rect(_) | Value::NumberRange(_) => true,
        Value::Dom(variant) => matches!(**variant, rbx_dom_weak::types::Variant::CFrame(_)),
        _ => false,
    }
}

#[derive(Default)]
pub struct Dom {
    slots: Vec<Slot>,
    /// Freed slots, reused by `create` (their generation was bumped)
    free_slots: Vec<u32>,
    /// Engine-held references that keep an instance (and its subtree root) from being collected
    pins: FxHashMap<InstanceId, u32>,
    /// Instances whose last pin was released since `take_unpinned` (lua::raw::collect looks at their trees again:
    /// nothing else signals that a tween ended on an instance already outside the DataModel)
    unpinned: Vec<InstanceId>,
    next_serial: u32,
    /// How many instances [`Dom::create_starting`] made
    starting: u32,
    pub defaults: Defaults,
    /// Bumped on every parent change anywhere (structure version)
    pub structure_version: u64,
    /// The epoch of shape marks ([`Dom::shape_mark`]): each slot holds the epoch in which its subtree last changed shape, so a
    /// reader that moves the epoch on ([`Dom::next_shape_epoch`]) knows which subtrees kept their shape since (the recorder's
    /// world walk, record/mod.rs). 0 until the first reader moves it on.
    shape_epoch: std::cell::Cell<u32>,
    /// Bumped on every property, attribute or tag change anywhere (what the world's query cache
    /// checks, with the structure version)
    pub write_version: u64,
    /// Bumped on direct property mutations that bypass `instance.rs::store` (`bump_version` /
    /// `note_written`): cached joint transforms and spatial-index deferred writes stay valid while
    /// this does not move
    pub direct_version: u64,
    /// Bumped on every name change anywhere (a child looked up by name reads its parent's child list and its children's names:
    /// the boundary profiler stamps such a read with both)
    pub name_version: u32,
    /// What sits above each instance a part's write asked about ([`Dom::ancestry`]), kept for the structure version it was worked
    /// out in: (that version, the answers by instance)
    ancestry: std::cell::RefCell<(u64, FxHashMap<InstanceId, Ancestry>)>,
    /// Models whose rig animation caches (animation::pose), with a version a change inside one bumps: a child
    /// attached or detached below it, or a Name / Part0 / Part1 / Scale / Attachment0 / Attachment1 written on it or below it
    rig_watch: FxHashMap<InstanceId, u32>,
    rig_props: [NameId; 6],
    /// Live slots of the classes someone asked to enumerate cheaply (`instances_of_class`), in
    /// slot order
    tracked: FxHashMap<ClassId, std::collections::BTreeSet<u32>>,
    /// The harness's own scripts, a bit a slot: mounted as the harness or under it (record/run.rs, lua/modules.rs
    /// mark_harness_tree), or cloned from one (instance.rs copy_one). Their module records are the harness's realm (lua/modules.rs
    /// private_realm) wherever they are moved; the mark is the instance's (a slot's bit is cleared when it is freed, and read for
    /// the slot's live generation alone), so a slot freed and made again is no one's
    harness_owned: Vec<u64>,
    /// Bitset by `ClassId` of the keys in `tracked`: `create_with_serial` and `free` test one bit
    /// instead of probing the hash map for every non-tracked class
    tracked_bits: Vec<u64>,
    /// Live instance count by `ClassId` for tracked classes (0 for untracked ones): O(1) reads for
    /// `count_of_class` and `tracked_count` without touching the hash map
    tracked_counts: Vec<u32>,
    /// What changed under the subtree the spatial index keeps, while it keeps one (world/broadphase.rs)
    pub watch: Option<Watch>,
    /// Each instance's home, by slot, once [`Dom::keep_homes`] named the home classes: its nearest ancestor of one of them (the
    /// WorldRoots and JointsService, where world/joints.rs and world/gravity.rs ask which world a part or a joint is in), kept
    /// as the tree changes so that question costs one lookup however deep the instance is
    homes: Vec<Option<InstanceId>>,
    /// What is above each home instance's home, by slot, kept with `homes` ([`Dom::homes_above`]): the outermost home it leads to
    /// and how many homes are above it, so whether any instance is in the Workspace, and how many WorldModels are above it, cost
    /// one lookup via its home however many WorldModels are nested above it
    above: Vec<Above>,
    /// Direct child home instances under each home instance (`homes[child] == Some(parent)`), so updating `above` below a moved
    /// home walks only nested homes rather than non-home descendants
    home_children: FxHashMap<InstanceId, Vec<InstanceId>>,
    /// Whether each class (by id) is a home class; empty while homes are not kept
    home_classes: Vec<bool>,
    /// Whether each class (by id) is one a [`WorldLog`] logs below an instance leaving its world, and whose writes it logs (the
    /// BaseParts but Terrain: [`Dom::keep_logged_classes`]); empty while none is named
    logged_classes: Vec<bool>,
    /// The properties no spatial index reads, the Workspace's or a WorldModel's ([`Dom::keep_unread`]: a part's collision group):
    /// a write of one leaves the instance out of the [`Watch`] and of its world's [`WorldLog`] alike ([`Dom::bump_version_of`])
    unread: Vec<NameId>,
    /// A stack reused to walk a subtree whose home changed ([`Dom::spread_home`])
    home_walk: Vec<InstanceId>,
    /// A stack reused to walk nested homes whose outermost home or depth changed ([`Dom::spread_above`])
    above_walk: Vec<InstanceId>,
    /// A stack reused to walk a subtree that leaves a followed world ([`Dom::log_world_leaving`])
    world_walk: Vec<InstanceId>,
    /// What changed in each world a spatial index of its own follows, by its home ([`Dom::follow_world`]: a WorldModel's,
    /// world/broadphase.rs `WorldIndex`)
    world_logs: FxHashMap<InstanceId, WorldLog>,
    /// The instances of the classes [`Dom::log_homes`] names (by id; empty while none is) whose home changed since
    /// [`Dom::take_home_log`] last took them, logged by whatever changed it (world/joints.rs: which rigid joints are in a world),
    /// and whether more changed than the log keeps (twice the slots and 4,096 more), which it then stops logging
    home_logged: Vec<bool>,
    home_log: Vec<InstanceId>,
    home_log_full: bool,
    /// The children of wide parents by name, built for the parents that are searched by name and kept as their lists
    /// change ([`Dom::find_child_counting`])
    child_names: std::cell::RefCell<ChildNames>,
}

/// The fewest children a parent's names are indexed from: below it a search of the list is a handful of compares
const INDEXED_FROM: usize = 33;

/// The places of wide parents' children by name ([`Dom::find_child_counting`]).
///
/// A child is found by name by going through its parent's children, comparing names: FindFirstChild, `parent.Child`,
/// a require by path. Among a few children nothing is faster. Among 10,000 (a map's parts in one folder, a list's
/// rows) a find of a late child or of none compares 10,000 names, and 10,000 such finds 100 million.
///
/// So a parent of [`INDEXED_FROM`] children or more whose finds have compared twice as many names as it has children
/// gets an index: by each name's hash, the places of the children of that name in rising order, whose first is the
/// first child of that name in the list's order, the one a search finds. Building it costs about what those compares
/// cost, so a parent searched once or twice never pays for one. The index then follows the list: a child added, taken
/// out as a client takes it out ([`Children::take`]: the last child moved into its place) or renamed moves one or two
/// entries. It is let go when the list is edited any other way, when it shrinks below the threshold, and when it is
/// written far more than read (4 writes a child since the last find).
///
/// What a find reports stays what the search reports: the child, and how many names the search compared to find it
/// (its place and one, or the whole list for a miss), which a script's FindFirstChild pays for (cost.rs FIND_CHILD).
#[derive(Default)]
struct ChildNames {
    /// By the parent's slot
    built: FxHashMap<u32, ChildIndex>,
    /// By the parent's slot: its generation, and the names its searches compared since
    debt: FxHashMap<u32, (u32, u32)>,
}

impl ChildNames {
    #[inline]
    fn indexed(&self) -> bool {
        !self.built.is_empty()
    }
}

struct ChildIndex {
    /// The parent's generation and the child version this is the index of, and how many children it holds
    generation: u32,
    child_version: u32,
    len: u32,
    /// Edits since a find last used it
    idle: u32,
    places: FxHashMap<u64, Places>,
}

/// The places of the children whose names have one hash, rising
enum Places {
    One(u32),
    Many(Box<Vec<u32>>),
}

#[inline]
fn name_key(name: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut hasher = rustc_hash::FxHasher::default();
    hasher.write(name);
    hasher.finish()
}

impl ChildIndex {
    fn of<'a>(generation: u32, child_version: u32, cap: usize, names: impl Iterator<Item = &'a [u8]>) -> ChildIndex {
        let mut index = ChildIndex {
            generation,
            child_version,
            len: 0,
            idle: 0,
            places: FxHashMap::with_capacity_and_hasher(cap, Default::default()),
        };
        for (place, name) in names.enumerate() {
            index.insert(name_key(name), place as u32);
        }
        index
    }

    /// Whether the place was not there yet (it never is: an index that says otherwise is let go)
    fn insert(&mut self, key: u64, place: u32) -> bool {
        use std::collections::hash_map::Entry;
        match self.places.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(Places::One(place));
            }
            Entry::Occupied(mut entry) => match entry.get_mut() {
                Places::One(only) => {
                    let only = *only;
                    if only == place {
                        return false;
                    }
                    *entry.get_mut() = Places::Many(Box::new(vec![only.min(place), only.max(place)]));
                }
                Places::Many(list) => match list.last() {
                    Some(&last) if last < place => list.push(place),
                    _ => match list.binary_search(&place) {
                        Ok(_) => return false,
                        Err(at) => list.insert(at, place),
                    },
                },
            },
        }
        self.len += 1;
        true
    }

    /// Whether the place was there (it always is)
    fn remove(&mut self, key: u64, place: u32) -> bool {
        use std::collections::hash_map::Entry;
        let Entry::Occupied(mut entry) = self.places.entry(key) else { return false };
        match entry.get_mut() {
            Places::One(only) => {
                if *only != place {
                    return false;
                }
                entry.remove();
            }
            Places::Many(list) => {
                let Ok(at) = list.binary_search(&place) else { return false };
                list.remove(at);
                if let [only] = list[..] {
                    *entry.get_mut() = Places::One(only);
                }
            }
        }
        self.len -= 1;
        true
    }

    /// The first place of this hash whose child `named` says has the name
    #[inline]
    fn first(&self, key: u64, named: impl Fn(u32) -> bool) -> Option<u32> {
        match self.places.get(&key)? {
            Places::One(place) => named(*place).then_some(*place),
            Places::Many(list) => list.iter().copied().find(|&place| named(place)),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Whether an indexed find is checked against the search it stands for (every test's finds are, but a test that
    /// times them)
    pub(crate) static VERIFY_CHILD_NAMES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// How many finds this thread's doms answered from an index
    pub(crate) static INDEXED_FINDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// What is above an instance's home ([`Dom::homes_above`]): the outermost home its homes lead to (the last of them, which is in
/// no home: the Workspace for an instance in it, a WorldModel out of every world, JointsService) and how many homes are above it,
/// that one included. None and 0 for an instance in no home.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Above {
    pub top: Option<InstanceId>,
    pub homes: u32,
}

/// What is above an instance ([`Dom::ancestry`]): how many ancestors it has, how many of them are Models that are no WorldModel
/// and the sum of those Models' own depths, and whether the top of its tree is the DataModel
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Ancestry {
    pub depth: u32,
    pub models: u32,
    pub model_depths: u64,
    pub in_game: bool,
}

impl Ancestry {
    /// How deep the top of the tree's first level is: the DataModel's child (the Workspace, ReplicatedStorage, ...) at 1, the
    /// topmost instance of a tree out of the DataModel at 0
    fn first_level(&self) -> u32 {
        if self.in_game { 2 } else { 1 }
    }

    /// The ancestors below the top of its tree's first level: below the DataModel's child it is under, or below the topmost
    /// instance of a tree out of the DataModel
    pub fn levels(&self) -> u32 {
        self.depth.saturating_sub(self.first_level())
    }

    /// The levels above each of its Models (as [`Ancestry::levels`] counts an instance's), summed
    pub fn model_levels(&self) -> u64 {
        self.model_depths.saturating_sub(u64::from(self.models) * u64::from(self.first_level()))
    }
}

/// What changed in a world a spatial index of its own follows since it last took the log (world/broadphase.rs `WorldIndex`: a
/// WorldModel's), read off the homes ([`Dom::home`], one lookup a change however deep the instance is), as [`Watch`] logs the
/// Workspace's: the instances attached in it, detached from it (with the parts below them, down to the homes in them, whose
/// worlds are their own: [`Dom::keep_logged_classes`]), put in place of another there or given another class there (`moved`),
/// and the parts written there (`written`, the same classes), each instance once in each until the index takes the log, however
/// often it changed. Past `limit` entries the log stops and says so (`overflowed`), and the index starts over from a walk of
/// its world, so a run that stops querying it keeps no more than that.
#[derive(Default)]
pub struct WorldLog {
    pub moved: Vec<InstanceId>,
    pub written: Vec<InstanceId>,
    pub limit: usize,
    pub overflowed: bool,
    /// The instances in `moved`, and those in `written`
    logged: FxHashSet<InstanceId>,
    written_logged: FxHashSet<InstanceId>,
}

impl WorldLog {
    /// What the log holds, `moved` and `written`, taken by the index: the log starts again with nothing in it.
    pub fn take(&mut self) -> (Vec<InstanceId>, Vec<InstanceId>) {
        clear_set(&mut self.logged);
        clear_set(&mut self.written_logged);
        (std::mem::take(&mut self.moved), std::mem::take(&mut self.written))
    }
}

/// What changed under `root` (the Workspace) since the spatial index last took the log (world/broadphase.rs): the instances
/// attached below it, detached from it (with the indexed instances below one, which may leave it later without passing through
/// the root: Destroy takes a model out first), put in place of another there or given another class there, and the indexed
/// instances freed (`moved`), and the indexed instances written (`written`), each instance once until the index takes the log
/// (`moved`: [`Watch::logged`]; `written`: [`flags::LOGGED`]), however often it moves or is written. Each entry is a few ids of
/// work for the index, so a change costs it what the change touched, never a walk of the root. Past `limit` entries (distinct
/// instances) the log stops and says so (`overflowed`), and the index starts over from the root, so a run that stops querying
/// keeps no more than that. A write of a property the index never reads ([`Dom::keep_unread`]) is not logged.
pub struct Watch {
    pub root: InstanceId,
    pub moved: Vec<InstanceId>,
    pub written: Vec<InstanceId>,
    pub limit: usize,
    pub overflowed: bool,
    /// A write reached an indexed instance without going through `instance.rs::store` (which files
    /// its grid unit directly via `broadphase::stored`): the next broadphase sync must refile any
    /// written parts, not only refresh their query entries
    pub unfiled_writes: bool,
    /// The instances in `moved` (a stale id stays apart from its slot's next instance)
    logged: FxHashSet<InstanceId>,
    /// A leaving subtree's walk (Dom::log_leaving)
    walk: Vec<InstanceId>,
}

impl Watch {
    pub fn new(root: InstanceId, limit: usize) -> Self {
        Watch { root, moved: Vec::new(), written: Vec::new(), limit, overflowed: false, unfiled_writes: false, logged: FxHashSet::default(), walk: Vec::new() }
    }

    fn room(&mut self) -> bool {
        if !self.overflowed && self.moved.len() + self.written.len() >= self.limit {
            self.overflowed = true;
            self.moved = Vec::new();
            self.written = Vec::new();
            self.unfiled_writes = false;
            self.logged = FxHashSet::default();
        }
        !self.overflowed
    }

    /// What the log holds, `moved` and `written`, taken by the index: the log starts again with nothing in it (the caller clears
    /// the written instances' [`flags::LOGGED`]).
    pub fn take(&mut self) -> (Vec<InstanceId>, Vec<InstanceId>) {
        clear_set(&mut self.logged);
        self.unfiled_writes = false;
        (std::mem::take(&mut self.moved), std::mem::take(&mut self.written))
    }

    /// Takes only `moved`, leaving `written` (and its [`flags::LOGGED`] marks) deferred until a spatial query reads entries
    /// or `written` grows near `limit`.
    pub fn take_moved(&mut self) -> Vec<InstanceId> {
        clear_set(&mut self.logged);
        std::mem::take(&mut self.moved)
    }
}

/// Empties a set that is filled again and emptied once a round (Watch::logged at each take of the log, the broadphase's walk
/// marks at each sync, the parts waiting for the spatial index each time it takes them in): in place while its table is near
/// what it held, else for a table the size of what it held. A clear writes every slot of the table, and a table keeps what a
/// burst grew it to, so after a million instances moved before one query each later round of one move and one query cleared
/// tables of two million slots (30 us of host time a round, 1.9 us before the burst); a round's clear now costs what it held.
/// Only a set read for membership is emptied so: a new table lists what it holds in another order.
pub(crate) fn clear_set<T>(set: &mut FxHashSet<T>) {
    let held = set.len();
    if outgrown(set.capacity(), held) {
        *set = FxHashSet::with_capacity_and_hasher(held, Default::default());
    } else {
        set.clear();
    }
}

/// Empties a map read by key alone that is filled again and emptied once a round, as [`clear_set`] empties a set, where the
/// round may take entries out before it ends (services/physics.rs Groups::unsent, at each loopback flush): `held` is what the
/// round put in it, the size its table is kept at.
pub(crate) fn clear_map<K, V>(map: &mut FxHashMap<K, V>, held: usize) {
    if outgrown(map.capacity(), held) {
        *map = FxHashMap::with_capacity_and_hasher(held, Default::default());
    } else {
        map.clear();
    }
}

/// Whether a table with room for `capacity` entries that held `held` in its round is replaced rather than cleared ([`clear_set`])
fn outgrown(capacity: usize, held: usize) -> bool {
    capacity > 4 * held.max(1024)
}

impl Dom {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `id` is one of the harness's own scripts ([`Dom::set_harness_owned`]): its slot's bit, for its live generation (a
    /// word and a bit on a cached require's path, the slot read only for a marked one)
    #[inline]
    pub(crate) fn harness_owned(&self, id: InstanceId) -> bool {
        let index = id.index as usize;
        self.harness_owned.get(index >> 6).is_some_and(|word| word & (1u64 << (index & 63)) != 0)
            && self.slots.get(index).is_some_and(|slot| slot.generation == id.generation && slot.instance.is_some())
    }

    /// `id` is one of the harness's own scripts from now on, wherever it goes (lua/modules.rs private_realm)
    pub(crate) fn set_harness_owned(&mut self, id: InstanceId) {
        let word = id.index as usize >> 6;
        if self.harness_owned.len() <= word {
            self.harness_owned.resize(word + 1, 0);
        }
        self.harness_owned[word] |= 1u64 << (id.index & 63);
    }

    /// What is above the live instance `id` ([`Ancestry`]), `kind` telling a class's (whether it is a Model that is no WorldModel,
    /// whether it is the DataModel). Worked out once a structure version (any parent change starts again) and kept for every
    /// instance the walk passed through, so writes to parts of a tree that did not move walk nothing, and a part next to one asked
    /// about walks one step.
    pub fn ancestry(&self, id: InstanceId, kind: impl Fn(ClassId) -> (bool, bool)) -> Ancestry {
        let mut cache = self.ancestry.borrow_mut();
        if cache.0 != self.structure_version {
            cache.0 = self.structure_version;
            cache.1.clear();
        }
        if let Some(found) = cache.1.get(&id) {
            return *found;
        }
        // (up to an ancestor already known or the top, then down again: a loop, however deep the tree is)
        let mut path = vec![id];
        let mut above = loop {
            let last = *path.last().expect("the path holds the instance");
            match self.at(last).parent {
                None => break Ancestry { depth: 0, models: 0, model_depths: 0, in_game: kind(self.at(last).class).1 },
                Some(parent) => match cache.1.get(&parent) {
                    Some(found) => break *found,
                    None => path.push(parent),
                },
            }
        };
        // (the topmost instance of the path, when the walk reached the top, is the tree's top: its own answer is that)
        let mut start = path.len();
        if self.at(*path.last().expect("the path holds the instance")).parent.is_none() {
            let top = path[path.len() - 1];
            cache.1.insert(top, above);
            start -= 1;
        }
        for index in (0..start).rev() {
            let at = path[index];
            let parent = self.at(at).parent.expect("an instance below another");
            // (the parent's own answer is `above`: its depth is what a Model parent adds to the sum)
            let model = kind(self.at(parent).class).0;
            above = Ancestry {
                depth: above.depth + 1,
                models: above.models + u32::from(model),
                model_depths: above.model_depths + if model { u64::from(above.depth) } else { 0 },
                in_game: above.in_game,
            };
            cache.1.insert(at, above);
        }
        above
    }

    /// Where the live instance `id` is for a write's price (lua/instance.rs write_place): 1 when `game()` is its topmost ancestor (it is
    /// in the DataModel), and 2 more when an ancestor of a class `layer` holds for is above it (a layer collector). Worked out once a
    /// structure version (a parent or class change anywhere starts again) and kept in the instance's slot, so writes to an instance
    /// whose tree did not move walk nothing.
    #[inline(always)]
    pub fn place_of(&self, id: InstanceId, game: impl FnOnce() -> InstanceId, layer: impl Fn(ClassId) -> bool) -> usize {
        let stamp = self.slots[id.index as usize].place.get();
        if stamp >> 2 == self.structure_version {
            return (stamp & 3) as usize;
        }
        self.place_walk(id, game, layer)
    }

    /// [`Dom::place_of`] worked out (out of line: once a structure version)
    #[inline(never)]
    fn place_walk(&self, id: InstanceId, game: impl FnOnce() -> InstanceId, layer: impl Fn(ClassId) -> bool) -> usize {
        let (mut top, mut node, mut under) = (id, self.at(id), false);
        while let Some(parent) = node.parent {
            node = self.at(parent);
            under |= layer(node.class);
            top = parent;
        }
        let place = usize::from(top == game()) | (usize::from(under) << 1);
        self.slots[id.index as usize].place.set(self.structure_version << 2 | place as u64);
        place
    }

    /// Reserves capacity in the slot arena before mounting a scanned tree so the arena grows once.
    pub fn reserve(&mut self, additional: usize) {
        self.slots.reserve(additional);
        if !self.home_classes.is_empty() {
            self.homes.reserve(additional);
            self.above.reserve(additional);
        }
    }

    /// Creates an unparented instance of `class` with the next serial (InstanceModule.Create).
    pub fn create(&mut self, reflection: &Reflection, class: ClassId) -> InstanceId {
        self.next_serial += 1;
        self.create_with_serial(reflection, class, self.next_serial)
    }

    /// Reserves `count` serials for instances made later ([`Dom::create_with_serial`]), as if they
    /// were made now; returns the first.
    pub fn reserve_serials(&mut self, count: u32) -> u32 {
        let first = self.next_serial + 1;
        self.next_serial += count;
        first
    }

    /// Creates an unparented instance of `class` that a session holds from its start but that is made when something looks for it
    /// (services/starting.rs): its serial is outside the run's numbering ([`STARTING_SERIALS`]), so no instance made later has
    /// another serial for it.
    pub fn create_starting(&mut self, reflection: &Reflection, class: ClassId) -> InstanceId {
        let serial = STARTING_SERIALS + self.starting;
        self.starting += 1;
        self.create_with_serial(reflection, class, serial)
    }

    /// Creates an unparented instance of `class` with a serial [`Dom::reserve_serials`] reserved.
    pub fn create_with_serial(&mut self, reflection: &Reflection, class: ClassId, serial: u32) -> InstanceId {
        let shape = self.shape_epoch.get();
        self.defaults.ensure(reflection, class);
        let name = match self.defaults.get(class, K::Name as NameId) {
            Some(Value::String(name)) => name.clone(),
            _ => Str::from(&*reflection.class(class).name),
        };
        let instance = Instance {
            class,
            serial,
            name,
            parent: None,
            children: Children::default(),
            place: 0,
            props: Props::default(),
            flags: 0,
            studio: STUDIO_UNKNOWN,
            version: 0,
            child_version: 0,
            cold: None,
        };
        if let Some(index) = self.free_slots.pop() {
            let slot = &mut self.slots[index as usize];
            slot.instance = Some(instance);
            slot.place.set(PLACE_UNKNOWN);
            slot.shape = shape;
            let generation = slot.generation;
            if self.is_tracked(class) {
                self.track_insert(class, index);
            }
            if let Some(home) = self.homes.get_mut(index as usize) {
                *home = None;
                self.above[index as usize] = Above::default();
            }
            return InstanceId { index, generation };
        }
        let index = self.slots.len() as u32;
        self.slots.push(Slot { generation: 0, instance: Some(instance), place: std::cell::Cell::new(PLACE_UNKNOWN), shape });
        if !self.home_classes.is_empty() {
            self.homes.push(None);
            self.above.push(Above::default());
        }
        if self.is_tracked(class) {
            self.track_insert(class, index);
        }
        InstanceId { index, generation: 0 }
    }

    #[inline(always)]
    fn is_tracked(&self, class: ClassId) -> bool {
        let word = (class as usize) >> 6;
        self.tracked_bits.get(word).is_some_and(|&bits| (bits >> (class & 63)) & 1 != 0)
    }

    #[inline(never)]
    fn track_insert(&mut self, class: ClassId, index: u32) {
        if let Some(set) = self.tracked.get_mut(&class)
            && set.insert(index)
        {
            self.tracked_counts[class as usize] = set.len() as u32;
        }
    }

    #[inline(never)]
    fn track_remove(&mut self, class: ClassId, index: u32) {
        if let Some(set) = self.tracked.get_mut(&class)
            && set.remove(&index)
        {
            self.tracked_counts[class as usize] = set.len() as u32;
        }
    }

    /// The live instances of exactly `class`, in slot order (the order of a walk over every
    /// slot). The first call for a class scans the arena; later ones read the index `create` /
    /// `free` keep for it.
    pub fn instances_of_class(&mut self, class: ClassId) -> Vec<InstanceId> {
        if !self.is_tracked(class) {
            self.track_class(class);
        }
        self.tracked[&class].iter().filter_map(|&index| self.id_at_slot(index)).collect()
    }

    /// Live slots of a class already tracked (`count_of_class` / `instances_of_class`), in slot order, without allocating.
    #[inline]
    pub fn tracked_slots(&self, class: ClassId) -> Option<&std::collections::BTreeSet<u32>> {
        if !self.is_tracked(class) {
            return None;
        }
        self.tracked.get(&class)
    }

    /// How many live instances of exactly `class` there are (the index [`Dom::instances_of_class`] keeps).
    #[inline]
    pub fn count_of_class(&mut self, class: ClassId) -> usize {
        if !self.is_tracked(class) {
            self.track_class(class);
        }
        self.tracked_counts[class as usize] as usize
    }

    /// [`Dom::count_of_class`] of a class counted already (0 for one no call has asked for yet)
    #[inline]
    pub fn tracked_count(&self, class: ClassId) -> usize {
        self.tracked_counts.get(class as usize).copied().unwrap_or(0) as usize
    }

    /// Gives a live instance another class in place (a bundle's placeholder becoming the bundle's root:
    /// project::plan), keeping its id, serial, stored values and children: the class index and the
    /// class's defaults follow, and the change counts as one to its properties and the tree.
    pub fn set_class(&mut self, reflection: &Reflection, id: InstanceId, class: ClassId) {
        let old = self.at(id).class;
        if old == class {
            return;
        }
        self.defaults.ensure(reflection, class);
        let was_home = self.is_home(id);
        if self.is_tracked(old) {
            self.track_remove(old, id.index);
        }
        if self.is_tracked(class) {
            self.track_insert(class, id.index);
        }
        let default_name = match self.defaults.get(class, K::Name as NameId) {
            Some(Value::String(name)) => name.clone(),
            _ => Str::from(&*reflection.class(class).name),
        };
        let instance = self.at_mut(id);
        instance.class = class;
        // (an instance with no stored name reads its class's: it has the name already unless the class's differs)
        let renamed = instance.stored(K::Name as NameId).is_none() && instance.name != default_name;
        instance.version = instance.version.wrapping_add(1);
        if renamed {
            self.rename(id, default_name);
            self.name_version = self.name_version.wrapping_add(1);
        }
        self.structure_version += 1;
        self.write_version += 1;
        self.shape_changed(id);
        if self.watched(id) {
            self.log_moved(id);
        }
        // (an instance that takes or leaves a logged class is logged as if its home changed: world/joints.rs works its joints out
        // again)
        if !self.home_logged.is_empty() {
            let logged = |class: ClassId| self.home_logged.get(class as usize).copied().unwrap_or(false);
            let class = if logged(class) { class } else { old };
            self.log_home(id, class);
        }
        if !self.world_logs.is_empty() {
            // (and what is below it, whose world it takes or gives back when it becomes or stops being a home; one that stops
            // being one drops its own log, so its index, if it becomes one again, starts over from a walk)
            let home = self.home(id);
            self.log_world_leaving(home, id, self.is_home(id) != was_home);
            if was_home && !self.is_home(id) {
                self.world_logs.remove(&id);
            }
        }
        // (one that becomes or stops being a WorldRoot moves its descendants' world)
        if self.is_home(id) != was_home {
            let old_home = self.home(id);
            if was_home {
                if let Some(parent_home) = old_home {
                    self.remove_home_child(parent_home, id);
                }
                self.above[id.index as usize] = Above::default();
                self.spread_home(id, old_home);
                self.home_children.remove(&id);
            } else {
                self.above[id.index as usize] = self.above_below(old_home);
                if let Some(parent_home) = old_home {
                    self.home_children.entry(parent_home).or_default().push(id);
                }
                self.spread_home(id, Some(id));
            }
        }
    }

    /// Keeps each instance's home from now on ([`Dom::home`]): its nearest ancestor of a class `is_home` (by class id) marks.
    /// Those of the instances that exist are worked out now, once.
    pub fn keep_homes(&mut self, is_home: Vec<bool>) {
        self.home_classes = is_home;
        self.homes.clear();
        self.homes.resize(self.slots.len(), None);
        self.above.clear();
        self.above.resize(self.slots.len(), Above::default());
        self.home_children.clear();
        let mut walk: Vec<(InstanceId, Option<InstanceId>)> =
            (0..self.slots.len() as u32).filter_map(|slot| self.id_at_slot(slot)).filter(|&id| self.at(id).parent.is_none()).map(|root| (root, None)).collect();
        while let Some((node, home)) = walk.pop() {
            // (a home is above each instance below it, so it was worked out before them)
            self.homes[node.index as usize] = home;
            let is_home = self.is_home(node);
            if is_home {
                self.above[node.index as usize] = self.above_below(home);
                if let Some(parent_home) = home {
                    self.home_children.entry(parent_home).or_default().push(node);
                }
            }
            let below = if is_home { Some(node) } else { home };
            walk.extend(self.at(node).children.iter().map(|&child| (child, below)));
        }
    }

    /// What is above an instance whose home is `home`: the outermost home `home` leads to (itself when it is in no home), and one
    /// home more than is above `home`.
    #[inline]
    fn above_below(&self, home: Option<InstanceId>) -> Above {
        match home {
            None => Above::default(),
            Some(home) => {
                let up = self.above[home.index as usize];
                Above { top: Some(up.top.unwrap_or(home)), homes: up.homes + 1 }
            }
        }
    }

    /// The outermost home above the live instance `id` and how many homes are above it ([`Above`]), found without walking its
    /// ancestors or its homes: none and 0 while homes are not kept.
    #[inline]
    pub fn homes_above(&self, id: InstanceId) -> Above {
        self.above_below(self.home(id))
    }

    /// The nearest ancestor of the live instance `id` of a home class ([`Dom::keep_homes`]: the WorldRoots and JointsService),
    /// found without walking its ancestors; None when it has none, and for every instance while homes are not kept.
    #[inline]
    pub fn home(&self, id: InstanceId) -> Option<InstanceId> {
        self.homes.get(id.index as usize).copied().flatten()
    }

    /// Whether the dom keeps homes ([`Dom::keep_homes`]): [`Dom::home`] and [`Dom::homes_above`] answer none until it does.
    pub fn keeps_homes(&self) -> bool {
        !self.home_classes.is_empty()
    }

    /// The next ancestor of `id` to look at for one of a home class: its home while the dom keeps homes, else its parent.
    /// Followed from an instance, it meets every ancestor of a home class, nearest first: one step per home above a kept
    /// instance, however deep it is (instance.rs's walk to a part's nearest WorldRoot takes one or two).
    #[inline]
    pub fn home_step(&self, id: InstanceId) -> Option<InstanceId> {
        if self.home_classes.is_empty() { self.at(id).parent } else { self.home(id) }
    }

    /// Whether the live instance `id` is a descendant of `ancestor` ([`Dom::is_descendant_of`]'s answer), read from the homes
    /// when `ancestor` is of a home class (the Workspace, a WorldModel) and the dom keeps them: one lookup when `ancestor` is in
    /// no home itself (the Workspace, JointsService, a WorldModel out of every world: whether it is the outermost home above
    /// `id`), however deep `id` is and however many WorldModels are nested above it; one lookup per home between them for a home
    /// inside another (no engine check asks one). Any other ancestor, a stale one included, is looked for up the tree (as is a
    /// stale `id`, which panics there).
    pub fn is_descendant_of_home(&self, id: InstanceId, ancestor: InstanceId) -> bool {
        let home_class = |node: &Instance| self.home_classes.get(node.class as usize).copied().unwrap_or(false);
        if !self.get(ancestor).is_some_and(home_class) || self.get(id).is_none() {
            return self.is_descendant_of(id, ancestor);
        }
        let top = self.homes_above(id).top;
        if self.home(ancestor).is_none() || top != self.homes_above(ancestor).top {
            return top == Some(ancestor);
        }
        let mut home = self.home(id);
        while let Some(node) = home {
            if node == ancestor {
                return true;
            }
            home = self.home(node);
        }
        false
    }

    /// Whether `id` is of a home class ([`Dom::keep_homes`]: a WorldRoot or JointsService), so its descendants' homes stop at it.
    pub fn is_home(&self, id: InstanceId) -> bool {
        !self.home_classes.is_empty() && self.home_classes.get(self.at(id).class as usize).copied().unwrap_or(false)
    }

    /// The home of a child of `parent`: `parent` itself when it is of a home class, else `parent`'s home.
    fn home_below(&self, parent: InstanceId) -> Option<InstanceId> {
        if self.is_home(parent) { Some(parent) } else { self.home(parent) }
    }

    /// Logs each instance of a class `logged` marks (by class id) whose home changes from now on, whatever changes it
    /// ([`Dom::take_home_log`]).
    pub fn log_homes(&mut self, logged: Vec<bool>) {
        self.home_logged = logged;
    }

    /// The logged instances whose home changed since the last take, in the order they changed ([`Dom::log_homes`]): one can be
    /// there more than once, or freed since. None when more changed than the log keeps: then any of them may have.
    pub fn take_home_log(&mut self) -> Option<Vec<InstanceId>> {
        if std::mem::take(&mut self.home_log_full) {
            return None;
        }
        Some(std::mem::take(&mut self.home_log))
    }

    fn remove_home_child(&mut self, parent: InstanceId, child: InstanceId) {
        if let Some(children) = self.home_children.get_mut(&parent) {
            if let Some(pos) = children.iter().position(|&id| id == child) {
                children.swap_remove(pos);
            }
            if children.is_empty() {
                self.home_children.remove(&parent);
            }
        }
    }

    /// Gives the live instance `id` the home `home`, logged when it is another and its class is ([`Dom::log_homes`]), and what is
    /// above it with it when `id` is a home; whether what is above it changed.
    #[inline]
    fn put_home(&mut self, id: InstanceId, home: Option<InstanceId>) -> bool {
        let slot = id.index as usize;
        let old = self.homes[slot];
        let is_home = self.is_home(id);
        if old != home {
            self.homes[slot] = home;
            self.log_home(id, self.at(id).class);
            if is_home {
                if let Some(old_home) = old {
                    self.remove_home_child(old_home, id);
                }
                if let Some(new_home) = home {
                    self.home_children.entry(new_home).or_default().push(id);
                }
            }
        }
        if is_home { self.put_above(id) } else { false }
    }

    /// Logs `id` when `class` is logged ([`Dom::log_homes`]): its home changed, or it took or left that class.
    #[inline]
    fn log_home(&mut self, id: InstanceId, class: ClassId) {
        if self.home_logged.get(class as usize).copied().unwrap_or(false) && !self.home_log_full {
            if self.home_log.len() < 2 * self.slots.len() + 4096 {
                self.home_log.push(id);
            } else {
                self.home_log_full = true;
                self.home_log = Vec::new();
            }
        }
    }

    /// Works out again what is above the live instance `id` from its home's; whether it changed.
    #[inline]
    fn put_above(&mut self, id: InstanceId) -> bool {
        let above = self.above_below(self.homes[id.index as usize]);
        std::mem::replace(&mut self.above[id.index as usize], above) != above
    }

    /// `child`'s home now that its parent changed: when it is another than it was, `child` and the descendants that take theirs
    /// from it get the new one (a walk of the subtree down to the homes in it), and when that moves `child` or a home below it
    /// to another outermost home, or under more or fewer homes, everything below that home is told so too (the rest of the
    /// subtree). A subtree moved within its world walks nothing.
    fn rehome(&mut self, child: InstanceId) {
        if self.home_classes.is_empty() {
            return;
        }
        let home = self.at(child).parent.and_then(|parent| self.home_below(parent));
        if self.homes[child.index as usize] == home {
            return;
        }
        let moved = self.put_home(child, home);
        if !self.is_home(child) {
            self.spread_home(child, home);
        } else if moved {
            self.spread_above(child);
        }
    }

    /// Gives `home` to the descendants of `id` down to and including the instances of a home class (below which the homes stay),
    /// and updates `above` on every nested home below one whose own changed.
    fn spread_home(&mut self, id: InstanceId, home: Option<InstanceId>) {
        let mut walk = std::mem::take(&mut self.home_walk);
        walk.clear();
        walk.extend(self.at(id).children.iter().copied());
        while let Some(node) = walk.pop() {
            let moved = self.put_home(node, home);
            if !self.is_home(node) {
                walk.extend(self.at(node).children.iter().copied());
            } else if moved {
                self.spread_above(node);
            }
        }
        self.home_walk = walk;
    }

    /// Works out again what is above each descendant home of the home `id` (whose own changed), their homes staying.
    fn spread_above(&mut self, id: InstanceId) {
        let mut walk = std::mem::take(&mut self.above_walk);
        walk.clear();
        if let Some(children) = self.home_children.get(&id) {
            walk.extend_from_slice(children);
        }
        while let Some(node) = walk.pop() {
            if self.put_above(node)
                && let Some(children) = self.home_children.get(&node)
            {
                walk.extend_from_slice(children);
            }
        }
        self.above_walk = walk;
    }

    #[inline(never)]
    fn track_class(&mut self, class: ClassId) {
        if !self.tracked.contains_key(&class) {
            let set: std::collections::BTreeSet<u32> = (0..self.slots.len() as u32)
                .filter(|&index| self.slots[index as usize].instance.as_ref().is_some_and(|i| i.class == class))
                .collect();
            let count = set.len() as u32;
            self.tracked.insert(class, set);
            let word = (class as usize) >> 6;
            if self.tracked_bits.len() <= word {
                self.tracked_bits.resize(word + 1, 0);
            }
            self.tracked_bits[word] |= 1u64 << (class & 63);
            if self.tracked_counts.len() <= class as usize {
                self.tracked_counts.resize(class as usize + 1, 0);
            }
            self.tracked_counts[class as usize] = count;
        }
    }

    /// Moves the shape epoch on ([`Dom::shape_mark`]) and returns the new one: marks made from now on are in it, later than every
    /// mark made before.
    pub fn next_shape_epoch(&self) -> u32 {
        let next = self.shape_epoch.get() + 1;
        self.shape_epoch.set(next);
        next
    }

    /// The epoch in which `id`'s subtree last changed shape: a child attached, detached, reordered or replaced at or below it, an
    /// instance at or below it given another class, `id` attached somewhere, or `id` made. Never earlier than a descendant's: a
    /// mark goes up to the first ancestor marked in the same epoch.
    pub fn shape_mark(&self, id: InstanceId) -> u32 {
        self.slots.get(id.index as usize).filter(|slot| slot.generation == id.generation).map_or(u32::MAX, |slot| slot.shape)
    }

    /// Marks `child`, attached to `parent` now, and `parent`'s ancestors ([`Dom::shape_mark`]). Marked before, while it was
    /// somewhere else, the child's mark says nothing of the ancestors it has now: they are marked from `parent` up.
    fn shape_attached(&mut self, child: InstanceId, parent: InstanceId) {
        self.slots[child.index as usize].shape = self.shape_epoch.get();
        self.shape_changed(parent);
    }

    /// Marks `id` and its ancestors in the shape epoch now ([`Dom::shape_mark`]); the first ancestor marked in it already has
    /// every ancestor above it marked (an instance attached somewhere is marked from its new parent up: [`Dom::shape_attached`])
    fn shape_changed(&mut self, id: InstanceId) {
        let epoch = self.shape_epoch.get();
        let mut at = Some(id);
        while let Some(node) = at {
            let slot = &mut self.slots[node.index as usize];
            if slot.shape == epoch {
                break;
            }
            slot.shape = epoch;
            at = slot.instance.as_ref().and_then(|instance| instance.parent);
        }
    }

    /// Frees an instance's slot (garbage collection: the caller made sure nothing references
    /// it). The slot's generation is bumped, so the id and every copy of it become stale.
    pub fn free(&mut self, id: InstanceId) -> Option<Instance> {
        let slot = self.slots.get_mut(id.index as usize)?;
        if slot.generation != id.generation {
            return None;
        }
        let instance = slot.instance.take()?;
        slot.generation = slot.generation.wrapping_add(1);
        if self.is_tracked(instance.class) {
            self.track_remove(instance.class, id.index);
        }
        // (the index drops what it held of it: the stale id says so)
        if instance.flags & flags::INDEXED != 0 {
            self.log_moved(id);
        }
        self.free_slots.push(id.index);
        self.pins.remove(&id);
        if let Some(word) = self.harness_owned.get_mut(id.index as usize >> 6) {
            *word &= !(1u64 << (id.index & 63));
        }
        self.rig_watch.remove(&id);
        self.world_logs.remove(&id);
        let names = self.child_names.get_mut();
        if !(names.built.is_empty() && names.debt.is_empty()) {
            names.built.remove(&id.index);
            names.debt.remove(&id.index);
        }
        if !self.home_classes.is_empty() {
            if self.home_classes.get(instance.class as usize).copied().unwrap_or(false) {
                if let Some(old_home) = self.homes[id.index as usize] {
                    self.remove_home_child(old_home, id);
                }
                self.home_children.remove(&id);
            }
            self.homes[id.index as usize] = None;
            self.above[id.index as usize] = Above::default();
        }
        Some(instance)
    }

    /// Keeps `id` alive while the engine holds it outside the tree (a playing tween, a tween's
    /// target, ...). Pins count: each `pin` needs one `unpin`.
    pub fn pin(&mut self, id: InstanceId) {
        if self.get(id).is_some() {
            *self.pins.entry(id).or_default() += 1;
        }
    }

    pub fn unpin(&mut self, id: InstanceId) {
        if let Some(count) = self.pins.get_mut(&id) {
            *count -= 1;
            if *count == 0 {
                self.pins.remove(&id);
                if self.unpinned.len() < UNPINNED_CAP {
                    self.unpinned.push(id);
                }
            }
        }
    }

    /// The instances unpinned since the last call.
    pub fn take_unpinned(&mut self) -> Vec<InstanceId> {
        std::mem::take(&mut self.unpinned)
    }

    pub fn unpinned_len(&self) -> usize {
        self.unpinned.len()
    }

    #[inline]
    pub fn is_pinned(&self, id: InstanceId) -> bool {
        self.pins.contains_key(&id)
    }

    /// (property values stored, their vectors' capacity, child ids' capacity, attributes, instances
    /// with signals) over every live instance (diagnostics)
    pub fn storage(&self) -> (usize, usize, usize, usize, usize) {
        let mut total = (0, 0, 0, 0, 0);
        for instance in self.slots.iter().filter_map(|slot| slot.instance.as_ref()) {
            total.0 += instance.props.len();
            total.1 += instance.props.capacity();
            total.2 += instance.children.capacity();
            total.3 += instance.cold().attributes.len();
            total.4 += instance.cold().signals.is_some() as usize;
        }
        total
    }

    /// Number of live instances.
    pub fn live_count(&self) -> usize {
        self.slots.len() - self.free_slots.len()
    }

    /// The live instances by where they are: (in the tree under `root`, the DataModel, itself included; alive outside it;
    /// destroyed, kept until the VM collects the last userdata that holds them)
    pub fn census(&self, root: Option<InstanceId>) -> (u64, u64, u64) {
        // (per slot: 0 not known yet, 1 under root, 2 not; a walk up stops at the first known ancestor and marks its path)
        let mut under = vec![0u8; self.slots.len()];
        if let Some(slot) = root.filter(|root| self.get(*root).is_some()).and_then(|root| under.get_mut(root.index as usize)) {
            *slot = 1;
        }
        let (mut inside, mut outside, mut destroyed) = (0, 0, 0);
        let mut path: Vec<usize> = Vec::new();
        for (index, slot) in self.slots.iter().enumerate() {
            let Some(instance) = slot.instance.as_ref() else { continue };
            if instance.has(flags::DESTROYED) {
                destroyed += 1;
                continue;
            }
            if under[index] == 0 {
                path.clear();
                path.push(index);
                let mut parent = instance.parent;
                let found = loop {
                    let Some(id) = parent else { break 2 };
                    let at = id.index as usize;
                    if under.get(at).copied().unwrap_or(2) != 0 {
                        break under[at];
                    }
                    path.push(at);
                    parent = self.get(id).and_then(|instance| instance.parent);
                };
                for &at in &path {
                    under[at] = found;
                }
            }
            if under[index] == 1 { inside += 1 } else { outside += 1 }
        }
        (inside, outside, destroyed)
    }

    /// Number of instances ever created (the last serial).
    pub fn created(&self) -> u32 {
        self.next_serial
    }

    #[inline]
    pub fn get(&self, id: InstanceId) -> Option<&Instance> {
        let slot = self.slots.get(id.index as usize)?;
        if slot.generation != id.generation {
            return None;
        }
        slot.instance.as_ref()
    }

    #[inline]
    pub fn get_mut(&mut self, id: InstanceId) -> Option<&mut Instance> {
        let slot = self.slots.get_mut(id.index as usize)?;
        if slot.generation != id.generation {
            return None;
        }
        slot.instance.as_mut()
    }

    /// The instance behind a live id (panics on a stale id: an engine bug).
    #[inline]
    pub fn at(&self, id: InstanceId) -> &Instance {
        self.get(id).expect("stale instance id")
    }

    #[inline]
    pub fn at_mut(&mut self, id: InstanceId) -> &mut Instance {
        self.get_mut(id).expect("stale instance id")
    }

    /// The id stored in slot `index` (for walks keyed by slot).
    pub fn id_at_slot(&self, index: u32) -> Option<InstanceId> {
        let slot = self.slots.get(index as usize)?;
        slot.instance.as_ref()?;
        Some(InstanceId { index, generation: slot.generation })
    }

    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// RawGet on an already-fetched `&Instance`: the stored value, else the class default (`None`: nil).
    #[inline]
    pub fn raw_get_of<'a>(&'a self, instance: &'a Instance, name: NameId) -> Option<&'a Value> {
        match instance.stored(name) {
            Some(Value::Nil) => None,
            Some(value) => Some(value),
            None => self.defaults.get(instance.class, name),
        }
    }

    /// RawGet: the stored value, else the class default (`None`: nil).
    #[inline]
    pub fn raw_get(&self, id: InstanceId, name: NameId) -> Option<&Value> {
        self.raw_get_of(self.at(id), name)
    }

    /// RawGet as a number (0 for nil or other types).
    #[inline]
    pub fn number(&self, id: InstanceId, name: NameId) -> Option<f64> {
        self.raw_get(id, name).and_then(Value::as_number)
    }

    #[inline]
    pub fn boolean(&self, id: InstanceId, name: NameId) -> Option<bool> {
        self.raw_get(id, name).and_then(Value::as_bool)
    }

    #[inline]
    pub fn class_of(&self, id: InstanceId) -> ClassId {
        self.at(id).class
    }

    #[inline]
    pub fn parent_of(&self, id: InstanceId) -> Option<InstanceId> {
        self.at(id).parent
    }

    #[inline]
    pub fn children_of(&self, id: InstanceId) -> &Children {
        &self.at(id).children
    }

    /// Where `id` is among its siblings: its place in its parent's children, so it orders siblings as GetChildren lists them
    /// without looking for it in the list.
    #[inline]
    pub fn sibling_place(&self, id: InstanceId) -> u32 {
        self.at(id).place
    }

    /// Starts watching `model` for the rig cache (the properties that change a rig are `props`); its version now.
    pub fn watch_rig(&mut self, model: InstanceId, props: [NameId; 6]) -> u32 {
        self.rig_props = props;
        *self.rig_watch.entry(model).or_insert(0)
    }

    /// `from` and its ancestors that are watched rigs: something below them changed.
    fn touch_rigs(&mut self, from: InstanceId) {
        if self.rig_watch.is_empty() {
            return;
        }
        let mut current = Some(from);
        while let Some(id) = current {
            if let Some(version) = self.rig_watch.get_mut(&id) {
                *version = version.wrapping_add(1);
            }
            current = self.get(id).and_then(|instance| instance.parent);
        }
    }

    /// A property of `id` was written: a watched rig changes when it is one of those that make a rig.
    pub fn touch_rigs_for_property(&mut self, id: InstanceId, name: NameId) {
        if !self.rig_watch.is_empty() && self.rig_props.contains(&name) {
            self.touch_rigs(id);
        }
    }

    /// Appends `child` to `parent`'s children and sets its parent (no events: RawParent).
    pub fn attach(&mut self, child: InstanceId, parent: InstanceId) {
        self.link(child, parent);
        self.rehome(child);
    }

    /// Removes `child` from its parent's children and clears its parent (no events). How many places a client's search for it
    /// passes ([`Dom::reparent`]).
    pub fn detach(&mut self, child: InstanceId) -> usize {
        let searched = self.unlink(child);
        self.rehome(child);
        searched
    }

    /// [`Dom::detach`], then [`Dom::attach`] to `parent` when there is one, with `child`'s home worked out once: a subtree moved
    /// within its world walks nothing for its homes. Returns how many places a playing client's search for `child` passes to take
    /// it out of its old parent's list ([`Children`]): those before it, none for the last (a client looks there first) or for a
    /// child with no parent. A Parent write prices them (cost.rs CHILD_SEARCHED); the dom itself takes the child out from its
    /// place.
    pub fn reparent(&mut self, child: InstanceId, parent: Option<InstanceId>) -> usize {
        let searched = self.unlink(child);
        if let Some(parent) = parent {
            self.link(child, parent);
        }
        self.rehome(child);
        searched
    }

    fn link(&mut self, child: InstanceId, parent: InstanceId) {
        self.touch_rigs(parent);
        let parent_instance = self.at_mut(parent);
        let place = parent_instance.children.slots.len() as u32;
        parent_instance.children.slots.push(child);
        parent_instance.child_version = parent_instance.child_version.wrapping_add(1);
        let instance = self.at_mut(child);
        instance.parent = Some(parent);
        instance.place = place;
        if self.child_names.get_mut().indexed() {
            let key = name_key(self.at(child).name.as_bytes());
            self.edit_child_names(parent, 1, |index| index.insert(key, place));
        }
        self.structure_version += 1;
        self.shape_attached(child, parent);
        if self.watched(parent) {
            self.log_moved(child);
        }
        if !self.world_logs.is_empty() {
            let home = self.home_below(parent);
            self.log_world(home, child, false);
        }
    }

    /// Takes `child` out of its parent's children, from its place, as a client does ([`Children::take`]): [`Dom::reparent`]'s
    /// count of what a client's search passes, its place (none for the last).
    fn unlink(&mut self, child: InstanceId) -> usize {
        let Some(parent) = self.at(child).parent else {
            return 0;
        };
        if self.watched(parent) {
            self.log_leaving(child);
        }
        if !self.world_logs.is_empty() {
            let home = self.home_below(parent);
            self.log_world_leaving(home, child, false);
        }
        self.touch_rigs(parent);
        let mut searched = 0;
        let taken = self.place_in(parent, child);
        if let Some(place) = taken {
            let moved = self.at_mut(parent).children.take(place);
            if !moved.is_empty() {
                searched = place;
            }
            for at in moved {
                let id = self.at(parent).children.slots[at];
                self.at_mut(id).place = at as u32;
            }
        }
        let parent_instance = self.at_mut(parent);
        parent_instance.child_version = parent_instance.child_version.wrapping_add(1);
        if let Some(place) = taken
            && self.child_names.get_mut().indexed()
        {
            // (a list long enough for an index took the child out by moving its last child into the place, unless the
            // child was the last: a shorter one, which closes the gap, has no index, and [`Dom::edit_child_names`] lets
            // one go that is left from when the list was longer)
            let key = name_key(self.at(child).name.as_bytes());
            let slots = &self.at(parent).children.slots;
            let last = slots.len() as u32;
            let moved = slots.get(place).map(|&moved| name_key(self.at(moved).name.as_bytes()));
            let place = place as u32;
            self.edit_child_names(parent, 1, |index| index.remove(key, place) && moved.is_none_or(|moved| index.remove(moved, last) && index.insert(moved, place)));
        }
        self.at_mut(child).parent = None;
        self.structure_version += 1;
        self.shape_changed(parent);
        searched
    }

    /// Where `child` is in `parent`'s children: its place (a list someone edited from outside the dom is searched).
    fn place_in(&self, parent: InstanceId, child: InstanceId) -> Option<usize> {
        let place = self.at(child).place as usize;
        let slots = &self.at(parent).children.slots;
        if slots.get(place) == Some(&child) { Some(place) } else { slots.iter().position(|&slot| slot == child) }
    }

    /// Hands `from`'s children to `to`, which has none, in their order and at their places (a project mount putting a script in a
    /// folder's place, before [`Dom::replace_child`]: project.rs ensure_child). Moves nothing's version, as the mount's own edit did.
    pub fn hand_children(&mut self, from: InstanceId, to: InstanceId) {
        self.forget_child_names(from);
        self.forget_child_names(to);
        let children = std::mem::take(&mut self.at_mut(from).children);
        for &child in &children {
            self.at_mut(child).parent = Some(to);
        }
        self.at_mut(to).children = children;
        self.shape_changed(from);
        self.shape_changed(to);
    }

    /// Puts `parent`'s children in `order`, a permutation of them (rur replays a place's Studio order: its engine/order.rs), each at
    /// its new place. Moves nothing's version: the caller bumps `child_version` and `structure_version` when anything moved.
    pub fn reorder_children(&mut self, parent: InstanceId, order: &[InstanceId]) {
        self.forget_child_names(parent);
        let mut children = std::mem::take(&mut self.at_mut(parent).children);
        children.slots.clear();
        children.slots.extend_from_slice(order);
        for (place, &child) in children.slots.iter().enumerate() {
            self.at_mut(child).place = place as u32;
        }
        self.at_mut(parent).children = children;
        self.shape_changed(parent);
    }

    /// Puts `first` (children of `parent`) before its other children, in this order; the others keep theirs.
    pub fn lead_children(&mut self, parent: InstanceId, first: &[InstanceId]) {
        let children = self.at(parent).children.slice();
        if children.starts_with(first) {
            return;
        }
        let mut order = first.to_vec();
        order.extend(children.iter().filter(|child| !first.contains(child)));
        self.reorder_children(parent, &order);
        let instance = self.at_mut(parent);
        instance.child_version = instance.child_version.wrapping_add(1);
        self.structure_version += 1;
    }

    /// Replaces `old` by `new` in the same child slot of `parent` (project EnsureChild).
    pub fn replace_child(&mut self, parent: InstanceId, old: InstanceId, new: InstanceId) {
        self.touch_rigs(parent);
        self.forget_child_names(parent);
        let place = self.place_in(parent, old);
        let parent_instance = self.at_mut(parent);
        if let Some(place) = place {
            parent_instance.children.slots[place] = new;
        }
        parent_instance.child_version = parent_instance.child_version.wrapping_add(1);
        self.at_mut(old).parent = None;
        let instance = self.at_mut(new);
        instance.parent = Some(parent);
        if let Some(place) = place {
            instance.place = place as u32;
        }
        self.structure_version += 1;
        self.shape_attached(new, parent);
        if self.watched(parent) {
            self.log_leaving(old);
            self.log_moved(new);
        }
        if !self.world_logs.is_empty() {
            let home = self.home_below(parent);
            // (and the parts below the new child, which leave this world when it is a WorldRoot holding them: handed over)
            self.log_world_leaving(home, old, false);
            self.log_world_leaving(home, new, true);
        }
        self.rehome(old);
        // (the new child holds what was handed to it, the old one's children when a project mount replaces a folder by a script:
        // their homes are worked out again, whatever the new child's own was)
        if !self.home_classes.is_empty() {
            let home = self.home_below(parent);
            self.put_home(new, home);
            let below = if self.is_home(new) { Some(new) } else { home };
            self.spread_home(new, below);
        }
    }

    /// Whether `node` is the watched root or below it.
    fn watched(&self, node: InstanceId) -> bool {
        let Some(watch) = &self.watch else { return false };
        if watch.overflowed {
            return false;
        }
        let root = watch.root;
        let mut current = Some(node);
        while let Some(id) = current {
            if id == root {
                return true;
            }
            current = self.get(id).and_then(|instance| instance.parent);
        }
        false
    }

    /// Logs `id` among the instances that moved, unless it is there already.
    fn log_moved(&mut self, id: InstanceId) {
        if let Some(watch) = &mut self.watch
            && !watch.logged.contains(&id)
            && watch.room()
        {
            watch.logged.insert(id);
            watch.moved.push(id);
        }
    }

    /// Logs `id`, leaving the watched root's subtree, and every indexed instance below it.
    fn log_leaving(&mut self, id: InstanceId) {
        self.log_moved(id);
        let Some(watch) = &mut self.watch else { return };
        let mut walk = std::mem::take(&mut watch.walk);
        walk.clear();
        self.at(id).children.copy_to(&mut walk);
        while let Some(node) = walk.pop() {
            let instance = self.at(node);
            instance.children.copy_to(&mut walk);
            if instance.flags & flags::INDEXED != 0 {
                self.log_moved(node);
            }
        }
        if let Some(watch) = &mut self.watch {
            watch.walk = walk;
        }
    }

    /// Names the classes (by id) a [`WorldLog`] logs below an instance that leaves its world, and whose writes it logs: the
    /// parts a world's index holds, which may leave it later without passing through it (world/mod.rs: the BaseParts but
    /// Terrain).
    pub fn keep_logged_classes(&mut self, classes: Vec<bool>) {
        self.logged_classes = classes;
    }

    /// Names the properties no spatial index reads (world/mod.rs: a part's CollisionGroup and CollisionGroupId), whose writes
    /// [`Dom::bump_version_of`] leaves out of the Workspace's log and every world's, from the run's start: before the Workspace's
    /// index is made too, when a WorldModel's index may already follow its world.
    pub fn keep_unread(&mut self, names: Vec<NameId>) {
        self.unread = names;
    }

    /// Starts (or starts over) the change log of the world whose home is `home` ([`WorldLog`]), up to `limit` entries.
    pub fn follow_world(&mut self, home: InstanceId, limit: usize) {
        self.world_logs.insert(home, WorldLog { limit, ..WorldLog::default() });
    }

    /// The change log of `home`'s world, while it is followed.
    pub fn world_log(&mut self, home: InstanceId) -> Option<&mut WorldLog> {
        self.world_logs.get_mut(&home)
    }

    /// Logs a change of `id` in the world of `home`, if it is followed: a write, or an attach, a detach, a replacement or a class.
    fn log_world(&mut self, home: Option<InstanceId>, id: InstanceId, written: bool) {
        let Some(log) = home.and_then(|home| self.world_logs.get_mut(&home)) else { return };
        if log.overflowed {
            return;
        }
        // (each instance once in each list until the index takes the log)
        if (written && log.written_logged.contains(&id)) || (!written && log.logged.contains(&id)) {
            return;
        }
        if log.moved.len() + log.written.len() >= log.limit {
            log.overflowed = true;
            log.moved = Vec::new();
            log.written = Vec::new();
            log.logged = FxHashSet::default();
            log.written_logged = FxHashSet::default();
        } else if written {
            log.written_logged.insert(id);
            log.written.push(id);
        } else {
            log.logged.insert(id);
            log.moved.push(id);
        }
    }

    /// Logs `id` and the parts below it ([`Dom::keep_logged_classes`]), down to the homes in it, leaving or changing in the world
    /// of `home` (if it is followed): what is below a home is in that home's world, so it is passed over unless `through` (`id`
    /// itself becoming or stopping being one).
    fn log_world_leaving(&mut self, home: Option<InstanceId>, id: InstanceId, through: bool) {
        if !home.is_some_and(|home| self.world_logs.contains_key(&home)) {
            return;
        }
        self.log_world(home, id, false);
        let mut walk = std::mem::take(&mut self.world_walk);
        walk.clear();
        if through || !self.is_home(id) {
            self.at(id).children.copy_to(&mut walk);
        }
        while let Some(node) = walk.pop() {
            let (class, home_class) = (self.at(node).class, self.is_home(node));
            if self.logged_classes.get(class as usize).copied().unwrap_or(false) {
                self.log_world(home, node, false);
            }
            if !home_class {
                self.at(node).children.copy_to(&mut walk);
            }
        }
        self.world_walk = walk;
    }

    /// Logs a write of an indexed instance for the spatial index, once until it takes the log ([`Dom::bump_version`] does this
    /// for every write through it).
    pub fn note_written(&mut self, id: InstanceId) {
        self.direct_version = self.direct_version.wrapping_add(1);
        self.note_written_inner(id, true);
    }

    #[inline]
    fn note_written_inner(&mut self, id: InstanceId, unfiled: bool) {
        let Some(slot) = self.slots.get_mut(id.index as usize) else { return };
        let Some(instance) = slot.instance.as_mut().filter(|_| slot.generation == id.generation) else { return };
        if instance.flags & flags::INDEXED == 0 {
            return;
        }
        if let Some(watch) = &mut self.watch {
            if unfiled {
                watch.unfiled_writes = true;
            }
            if instance.flags & flags::LOGGED == 0 && watch.room() {
                instance.flags |= flags::LOGGED;
                watch.written.push(id);
            }
        }
    }

    /// Whether `ancestor` is a (strict) ancestor of `id`.
    pub fn is_descendant_of(&self, id: InstanceId, ancestor: InstanceId) -> bool {
        self.is_descendant_of_steps(id, ancestor).0
    }

    /// [`Dom::is_descendant_of`], and how many ancestors it looked at.
    pub fn is_descendant_of_steps(&self, id: InstanceId, ancestor: InstanceId) -> (bool, usize) {
        let mut steps = 0;
        let mut current = self.at(id).parent;
        while let Some(node) = current {
            steps += 1;
            if node == ancestor {
                return (true, steps);
            }
            current = self.at(node).parent;
        }
        (false, steps)
    }

    /// Descendants in preorder (GetDescendants' order). The walks of the tree keep their own stack and never recurse: a script
    /// can build a chain of instances deeper than any thread's stack holds frames for.
    pub fn descendants(&self, id: InstanceId) -> Vec<InstanceId> {
        self.descendants_where(id, |_| true)
    }

    /// Number of descendants below `id`, without allocating a result vector.
    pub fn descendant_count(&self, id: InstanceId) -> usize {
        let direct = &self.at(id).children.slots;
        if direct.is_empty() {
            return 0;
        }
        thread_local! {
            static COUNT_STACK: std::cell::RefCell<Vec<InstanceId>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        COUNT_STACK.with(|cell| {
            let mut local;
            let mut guard = cell.try_borrow_mut();
            let stack: &mut Vec<InstanceId> = match &mut guard {
                Ok(vec) => {
                    vec.clear();
                    vec
                }
                Err(_) => {
                    local = Vec::new();
                    &mut local
                }
            };
            let mut count = direct.len();
            for &child in direct {
                if !self.at(child).children.slots.is_empty() {
                    stack.push(child);
                }
            }
            while let Some(node) = stack.pop() {
                let children = &self.at(node).children.slots;
                count += children.len();
                for &child in children {
                    if !self.at(child).children.slots.is_empty() {
                        stack.push(child);
                    }
                }
            }
            count
        })
    }

    /// Visits each descendant of `id` in preorder (`GetDescendants`' order) until `visit` returns `false`,
    /// reusing a thread-local traversal stack to avoid per-walk heap allocations.
    pub fn visit_descendants(&self, id: InstanceId, mut visit: impl FnMut(InstanceId) -> bool) -> usize {
        let direct = &self.at(id).children.slots;
        if direct.is_empty() {
            return 0;
        }
        thread_local! {
            static VISIT_STACK: std::cell::RefCell<Vec<InstanceId>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        VISIT_STACK.with(|cell| {
            let mut local;
            let mut guard = cell.try_borrow_mut();
            let stack: &mut Vec<InstanceId> = match &mut guard {
                Ok(vec) => {
                    vec.clear();
                    vec
                }
                Err(_) => {
                    local = Vec::new();
                    &mut local
                }
            };
            stack.extend(direct.iter().rev().copied());
            let mut visited = 0usize;
            while let Some(node) = stack.pop() {
                visited += 1;
                if !visit(node) {
                    break;
                }
                let children = &self.at(node).children.slots;
                if !children.is_empty() {
                    stack.extend(children.iter().rev().copied());
                }
            }
            visited
        })
    }

    /// The descendants of `id` for which `keep` holds, in [`Dom::descendants`]' order, without
    /// listing the others.
    pub fn descendants_where(&self, id: InstanceId, keep: impl Fn(&Instance) -> bool) -> Vec<InstanceId> {
        let mut result = Vec::new();
        let mut stack: Vec<InstanceId> = self.at(id).children.iter().rev().copied().collect();
        while let Some(node) = stack.pop() {
            let instance = self.at(node);
            if keep(instance) {
                result.push(node);
            }
            stack.extend(instance.children.iter().rev());
        }
        result
    }

    /// Root plus descendants breadth-first (the order FireDescendantEvents fires in).
    pub fn subtree_breadth_first(&self, root: InstanceId) -> Vec<InstanceId> {
        let mut list = vec![root];
        let mut index = 0;
        while index < list.len() {
            let node = list[index];
            self.at(node).children.copy_to(&mut list);
            index += 1;
        }
        list
    }

    /// The subtree with every instance after its children (children in order): FireAncestryChanged's order.
    pub fn subtree_post_order(&self, root: InstanceId) -> Vec<InstanceId> {
        // (the stack order, each instance before its children and the last child first, read backwards)
        let mut result = self.subtree_stack_order(root);
        result.reverse();
        result
    }

    /// Root plus descendants in an old FireAncestryChanged's order (a stack: last child first).
    pub fn subtree_stack_order(&self, root: InstanceId) -> Vec<InstanceId> {
        let mut result = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            result.push(node);
            self.at(node).children.copy_to(&mut stack);
        }
        result
    }

    /// GetFullName: names from below the service provider at the root (the DataModel, UserSettings) down to `id`, dot
    /// separated; a parentless tree of other objects keeps its root's name.
    pub fn full_name(&self, reflection: &Reflection, id: InstanceId) -> String {
        self.full_name_counted(reflection, id).0
    }

    /// [`Dom::full_name`], and how many names it joined (what a client's GetFullName walks: cost.rs full_name).
    pub fn full_name_counted(&self, reflection: &Reflection, id: InstanceId) -> (String, usize) {
        let provider = reflection.class_id("ServiceProvider");
        let is_provider = |node: InstanceId| provider.is_some_and(|class| reflection.class(self.at(node).class).is_a(class));
        // a service provider's own full name is its Name (`game:GetFullName() == game.Name` in a playing client, Studio
        // 0.744: tools/parity/probes/instances.luau); below one, paths start at its child (Studio 0.748: Workspace.Terrain,
        // UserSettings():GetService("UserGameSettings") is "GameSettings", settings().Rendering is "Rendering", while a
        // parentless Folder's Part is "Folder.Part")
        if is_provider(id) {
            return (self.at(id).name.to_str_lossy().into_owned(), 1);
        }
        let mut parts: Vec<&Str> = Vec::new();
        let mut current = Some(id);
        while let Some(node) = current {
            let instance = self.at(node);
            if is_provider(node) {
                break;
            }
            parts.push(&instance.name);
            current = instance.parent;
        }
        let mut result = String::new();
        for (index, part) in parts.iter().rev().enumerate() {
            if index > 0 {
                result.push('.');
            }
            result.push_str(&part.to_str_lossy());
        }
        (result, parts.len())
    }

    /// First child named `name`.
    #[inline]
    pub fn find_child(&self, parent: InstanceId, name: &[u8]) -> Option<InstanceId> {
        self.find_child_counting(parent, name).0
    }

    /// The first child named `name`, and how many children's names a search of the list compares to find it: its place
    /// and one, or every child for a miss (what a script's FindFirstChild pays for, cost.rs FIND_CHILD). A wide parent
    /// that is searched again and again answers from an index of its children's names ([`ChildNames`]), with the same
    /// two answers.
    pub fn find_child_counting(&self, parent: InstanceId, name: &[u8]) -> (Option<InstanceId>, usize) {
        let instance = self.at(parent);
        let slots = &instance.children.slots;
        let search = || match slots.iter().position(|&child| self.at(child).name.as_bytes() == name) {
            Some(place) => (Some(slots[place]), place + 1),
            None => (None, slots.len()),
        };
        if slots.len() < INDEXED_FROM {
            return search();
        }
        let mut names = self.child_names.borrow_mut();
        let names = &mut *names;
        if let Some(index) = names.built.get_mut(&parent.index) {
            if index.generation == parent.generation && index.child_version == instance.child_version && index.len as usize == slots.len() {
                index.idle = 0;
                let found = index.first(name_key(name), |place| slots.get(place as usize).is_some_and(|&child| self.at(child).name.as_bytes() == name));
                let answer = match found {
                    Some(place) => (Some(slots[place as usize]), place as usize + 1),
                    None => (None, slots.len()),
                };
                #[cfg(test)]
                {
                    INDEXED_FINDS.with(|count| count.set(count.get() + 1));
                    if VERIFY_CHILD_NAMES.with(std::cell::Cell::get) {
                        assert_eq!(answer, search(), "the index of {parent:?}'s children's names answers as a search of them");
                    }
                }
                return answer;
            }
            names.built.remove(&parent.index);
        }
        let answer = search();
        let debt = names.debt.entry(parent.index).or_insert((parent.generation, 0));
        if debt.0 != parent.generation {
            *debt = (parent.generation, 0);
        }
        debt.1 = debt.1.saturating_add(answer.1 as u32);
        if debt.1 as usize >= 2 * slots.len() {
            names.debt.remove(&parent.index);
            let index = ChildIndex::of(parent.generation, instance.child_version, slots.len(), slots.iter().map(|&child| self.at(child).name.as_bytes()));
            names.built.insert(parent.index, index);
        }
        answer
    }

    pub fn find_child_of_class(&self, parent: InstanceId, class: ClassId) -> Option<InstanceId> {
        self.at(parent).children.iter().copied().find(|&child| self.at(child).class == class)
    }

    /// Sets the effective name after the Name property changed.
    pub fn refresh_name(&mut self, reflection: &Reflection, id: InstanceId) {
        let instance = self.at(id);
        let name = match instance.stored(K::Name as NameId) {
            Some(Value::String(name)) => name.clone(),
            Some(Value::Nil) => Str::default(),
            Some(_) | None => match self.defaults.get(instance.class, K::Name as NameId) {
                Some(Value::String(name)) => name.clone(),
                _ => Str::from(&*reflection.class(instance.class).name),
            },
        };
        self.rename(id, name);
        self.name_version = self.name_version.wrapping_add(1);
    }

    /// Gives `id` the effective name `name`: its parent's index of its children's names follows.
    fn rename(&mut self, id: InstanceId, name: Str) {
        if self.child_names.get_mut().indexed()
            && let Some(parent) = self.at(id).parent
        {
            let instance = self.at(id);
            let (old, new, place) = (name_key(instance.name.as_bytes()), name_key(name.as_bytes()), instance.place);
            if self.at(parent).children.slots.get(place as usize) != Some(&id) {
                self.forget_child_names(parent);
            } else if old != new {
                self.edit_child_names(parent, 0, |index| index.remove(old, place) && index.insert(new, place));
            }
        }
        self.at_mut(id).name = name;
    }

    /// Lets go of `parent`'s index of its children's names: its list is edited in a way the index does not follow.
    fn forget_child_names(&mut self, parent: InstanceId) {
        let names = self.child_names.get_mut();
        if names.indexed() {
            names.built.remove(&parent.index);
        }
    }

    /// Takes an edit of `parent`'s children, made just now (its child version moved `bumps` times for it), into its index
    /// of their names when it has one: `edit` says whether the index held what the edit took for granted. An index of
    /// another version of the list (an edit this was not told of), one that disagrees, one of a list now too short for
    /// one and one that is edited and never read are let go: the next finds search the list, and build one again if
    /// they are many.
    fn edit_child_names(&mut self, parent: InstanceId, bumps: u32, edit: impl FnOnce(&mut ChildIndex) -> bool) {
        let instance = self.at(parent);
        let (after, len) = (instance.child_version, instance.children.slots.len());
        let names = self.child_names.get_mut();
        let Some(index) = names.built.get_mut(&parent.index) else { return };
        index.idle = index.idle.saturating_add(1);
        if index.generation == parent.generation
            && index.child_version == after.wrapping_sub(bumps)
            && len >= INDEXED_FROM
            && index.idle as usize <= 4 * len + 64
            && edit(index)
            && index.len as usize == len
        {
            index.child_version = after;
        } else {
            names.built.remove(&parent.index);
        }
    }

    /// Stores `value` as RawSet does with one property lookup: (whether RawGet's value changed,
    /// the previous RawGet value when it did (nil when it was unset without a default); nil
    /// otherwise).
    pub fn exchange(&mut self, id: InstanceId, name: NameId, value: Value) -> (bool, Value) {
        let slot = &mut self.slots[id.index as usize];
        assert!(slot.generation == id.generation, "stale instance id");
        let instance = slot.instance.as_mut().expect("stale instance id");
        if value.references_instance() {
            instance.flags |= flags::HOLDS_REFS;
        }
        let props = instance.props.own_mut();
        match props.binary_search_by_key(&name, |(n, _)| *n) {
            Ok(index) => {
                let stored = &mut props[index].1;
                // (a stored nil reads as nil: RawGet does not fall back to the default)
                let same = match &*stored {
                    Value::Nil => value.is_nil(),
                    old => old.same(&value),
                };
                // (a number or a float datatype equal to the one held, -0 for 0 too, leaves the held one: a client keeps it.
                // Measured, Studio 0.747, a playing client and a server: NumberValue, Vector3Value, CFrameValue, Color3Value, a
                // part's Position, Transparency and CFrame, an Attachment's CFrame, a Weld's C0, a Frame's Rotation and Position,
                // each way; tools/parity/probes/cframe_stores.luau `equal`. Another equal value is stored, as a cache may know its
                // own by pointer: services/localization.rs)
                if !same {
                    return (true, std::mem::replace(stored, value));
                }
                if !keeps_held(&value) {
                    *stored = value;
                }
                (false, Value::Nil)
            }
            Err(index) => {
                let default = self.defaults.get(instance.class, name);
                let same = match default {
                    Some(old) => old.same(&value),
                    None => value.is_nil(),
                };
                let old = if same { Value::Nil } else { default.cloned().unwrap_or(Value::Nil) };
                let value = match default {
                    Some(held) if same && keeps_held(&value) => held.clone(),
                    _ => value,
                };
                props.insert(index, (name, value));
                (!same, old)
            }
        }
    }

    pub fn bump_version(&mut self, id: InstanceId) {
        let instance = self.at_mut(id);
        instance.version = instance.version.wrapping_add(1);
        let (indexed, class) = (instance.flags & flags::INDEXED != 0, instance.class);
        self.write_version = self.write_version.wrapping_add(1);
        self.direct_version = self.direct_version.wrapping_add(1);
        if indexed {
            self.note_written_inner(id, true);
        }
        // (a followed world's log keeps its parts' writes alone, as the Workspace's keeps those of the parts it indexes: its
        // index reads nothing else)
        if !self.world_logs.is_empty() && self.logged_classes.get(class as usize).copied().unwrap_or(false) {
            let home = self.home(id);
            self.log_world(home, id, true);
        }
    }

    /// [`Dom::bump_version`] for a write of the property `name` through `instance.rs::store`: one no spatial index reads
    /// ([`Dom::keep_unread`], a part's collision group) leaves the instance out of the Workspace's log and its world's, whichever
    /// of their indexes was made, so a collision-group change does not have an index read every part whose id it changed again.
    pub fn bump_version_of(&mut self, id: InstanceId, name: NameId) {
        if self.unread.contains(&name) {
            let instance = self.at_mut(id);
            instance.version = instance.version.wrapping_add(1);
            self.write_version = self.write_version.wrapping_add(1);
        } else {
            let instance = self.at_mut(id);
            instance.version = instance.version.wrapping_add(1);
            let (indexed, class) = (instance.flags & flags::INDEXED != 0, instance.class);
            self.write_version = self.write_version.wrapping_add(1);
            if indexed {
                self.note_written_inner(id, false);
            }
            if !self.world_logs.is_empty() && self.logged_classes.get(class as usize).copied().unwrap_or(false) {
                let home = self.home(id);
                self.log_world(home, id, true);
            }
        }
    }
}

/// Bitmask returned by [`Dom::write_part_motion`] recording which properties changed.
pub const MOTION_CFRAME: u8 = 1 << 0;
pub const MOTION_VELOCITY: u8 = 1 << 1;
pub const MOTION_ASSEMBLY_LINEAR: u8 = 1 << 2;
pub const MOTION_ASSEMBLY_ANGULAR: u8 = 1 << 3;
pub const MOTION_ROT_VELOCITY: u8 = 1 << 4;

#[inline]
fn clean_f32(v: f32) -> bool {
    v.is_finite() && v.to_bits() != 0x8000_0000
}

#[inline]
fn cframe_is_clean(cf: &rbx_dom_weak::types::CFrame) -> bool {
    let p = &cf.position;
    let o = &cf.orientation;
    clean_f32(p.x)
        && clean_f32(p.y)
        && clean_f32(p.z)
        && clean_f32(o.x.x)
        && clean_f32(o.x.y)
        && clean_f32(o.x.z)
        && clean_f32(o.y.x)
        && clean_f32(o.y.y)
        && clean_f32(o.y.z)
        && clean_f32(o.z.x)
        && clean_f32(o.z.y)
        && clean_f32(o.z.z)
}

#[inline]
fn cframe_bits_eq(a: &rbx_dom_weak::types::CFrame, b: &rbx_dom_weak::types::CFrame) -> bool {
    let (ap, bp) = (&a.position, &b.position);
    let (ao, bo) = (&a.orientation, &b.orientation);
    ap.x.to_bits() == bp.x.to_bits()
        && ap.y.to_bits() == bp.y.to_bits()
        && ap.z.to_bits() == bp.z.to_bits()
        && ao.x.x.to_bits() == bo.x.x.to_bits()
        && ao.x.y.to_bits() == bo.x.y.to_bits()
        && ao.x.z.to_bits() == bo.x.z.to_bits()
        && ao.y.x.to_bits() == bo.y.x.to_bits()
        && ao.y.y.to_bits() == bo.y.y.to_bits()
        && ao.y.z.to_bits() == bo.y.z.to_bits()
        && ao.z.x.to_bits() == bo.z.x.to_bits()
        && ao.z.y.to_bits() == bo.z.y.to_bits()
        && ao.z.z.to_bits() == bo.z.z.to_bits()
}

impl Dom {
    /// Bulk-publishes a physics step's CFrame and velocity updates for one BasePart with a single
    /// slot lookup, in-place `CFrame`/`Vector3` mutation when unshared, and a single version/log
    /// update. Preserves exact `Dom::exchange` + `Dom::bump_version_of` semantics.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write_part_motion<const INVALID_ROTATION: bool>(
        &mut self,
        id: InstanceId,
        cframe_name: NameId,
        vel_name: NameId,
        asm_lin: Option<NameId>,
        asm_ang: Option<NameId>,
        rot_vel: Option<NameId>,
        moved: glam::Vec3,
        single_position: Option<glam::Vec3>,
        turn: glam::Quat,
        centre: Option<glam::Vec3>,
        linear: glam::Vec3,
        omega: glam::Vec3,
        frame_spare: &mut Option<Rc<rbx_dom_weak::types::Variant>>,
    ) -> (u8, glam::Vec3) {
        use rbx_dom_weak::types::{self as dom, Variant};

        let slot = &mut self.slots[id.index as usize];
        assert!(slot.generation == id.generation, "stale instance id");
        let instance = slot.instance.as_mut().expect("stale instance id");
        let class = instance.class;
        let props = instance.props.own_mut();
        let mut changed_mask = 0u8;

        // 1. CFrame update (in-place when Rc::strong_count == 1, 3-add translation fast path when !centre)
        let final_frame = |mut cf: dom::CFrame| {
            if let Some(p) = single_position {
                cf.position = dom::Vector3::new(p.x, p.y, p.z);
            }
            if INVALID_ROTATION {
                let nan = dom::Vector3::new(f32::NAN, f32::NAN, f32::NAN);
                cf.orientation = dom::Matrix3::new(nan, nan, nan);
            }
            cf
        };
        let part_velocity = match props.binary_search_by_key(&cframe_name, |(n, _)| *n) {
            Ok(index) => match &mut props[index].1 {
                Value::Dom(rc) if matches!(&**rc, Variant::CFrame(_)) => {
                    let old_cf = match &**rc {
                        Variant::CFrame(cf) => *cf,
                        _ => unreachable!(),
                    };
                    let (new_cf, pv) = match centre {
                        Some(c) => {
                            let cur = crate::world::frame::to_affine(&old_cf);
                            let target = glam::Affine3A::from_translation(c + moved)
                                * glam::Affine3A::from_quat(turn)
                                * glam::Affine3A::from_translation(-c)
                                * cur;
                            let r = glam::Vec3::from(target.translation) - (c + moved);
                            (crate::world::frame::from_affine(&target), linear + omega.cross(r))
                        }
                        None => {
                            if cframe_is_clean(&old_cf) {
                                let mut cf = old_cf;
                                cf.position.x += moved.x;
                                cf.position.y += moved.y;
                                cf.position.z += moved.z;
                                (cf, linear)
                            } else {
                                let target = glam::Affine3A::from_translation(moved)
                                    * crate::world::frame::to_affine(&old_cf);
                                (crate::world::frame::from_affine(&target), linear)
                            }
                        }
                    };
                    let new_cf = final_frame(new_cf);
                    let changed = new_cf != old_cf;
                    if changed || !cframe_bits_eq(&new_cf, &old_cf) {
                        if let Some(Variant::CFrame(slot_cf)) = Rc::get_mut(rc) {
                            *slot_cf = new_cf;
                        } else {
                            let next = Variant::CFrame(new_cf);
                            let stored = match frame_spare.take() {
                                Some(mut spare) if Rc::strong_count(&spare) == 1 => {
                                    *Rc::make_mut(&mut spare) = next;
                                    spare
                                }
                                _ => Rc::new(next),
                            };
                            *rc = stored;
                        }
                        if changed {
                            changed_mask |= MOTION_CFRAME;
                        }
                    }
                    pv
                }
                stored => {
                    let cur = crate::world::frame::affine_of(Some(stored));
                    let (target, pv) = match centre {
                        Some(c) => {
                            let target = glam::Affine3A::from_translation(c + moved)
                                * glam::Affine3A::from_quat(turn)
                                * glam::Affine3A::from_translation(-c)
                                * cur;
                            let r = glam::Vec3::from(target.translation) - (c + moved);
                            (target, linear + omega.cross(r))
                        }
                        None => (glam::Affine3A::from_translation(moved) * cur, linear),
                    };
                    let next = Variant::CFrame(final_frame(crate::world::frame::from_affine(&target)));
                    let val = Value::Dom(match frame_spare.take() {
                        Some(mut spare) if Rc::strong_count(&spare) == 1 => {
                            *Rc::make_mut(&mut spare) = next;
                            spare
                        }
                        _ => Rc::new(next),
                    });
                    let same = match &*stored {
                        Value::Nil => false,
                        old => old.same(&val),
                    };
                    let old = std::mem::replace(stored, val);
                    if let Value::Dom(prev) = old
                        && Rc::strong_count(&prev) == 1
                    {
                        *frame_spare = Some(prev);
                    }
                    if !same {
                        changed_mask |= MOTION_CFRAME;
                    }
                    pv
                }
            },
            Err(index) => {
                let default = self.defaults.get(class, cframe_name);
                let cur = crate::world::frame::affine_of(default);
                let (target, pv) = match centre {
                    Some(c) => {
                        let target = glam::Affine3A::from_translation(c + moved)
                            * glam::Affine3A::from_quat(turn)
                            * glam::Affine3A::from_translation(-c)
                            * cur;
                        let r = glam::Vec3::from(target.translation) - (c + moved);
                        (target, linear + omega.cross(r))
                    }
                    None => (glam::Affine3A::from_translation(moved) * cur, linear),
                };
                let next = Variant::CFrame(final_frame(crate::world::frame::from_affine(&target)));
                let val = Value::Dom(match frame_spare.take() {
                    Some(mut spare) if Rc::strong_count(&spare) == 1 => {
                        *Rc::make_mut(&mut spare) = next;
                        spare
                    }
                    _ => Rc::new(next),
                });
                let same = default.is_some_and(|old| old.same(&val));
                props.insert(index, (cframe_name, val));
                if !same {
                    changed_mask |= MOTION_CFRAME;
                }
                pv
            }
        };

        // 2. Velocity Vector3 updates (in-place when stored, skipping unchanged values)
        let mut write_vec3 = |name: NameId, v: glam::Vec3, bit: u8| {
            let target = dom::Vector3::new(v.x, v.y, v.z);
            match props.binary_search_by_key(&name, |(n, _)| *n) {
                Ok(idx) => match &mut props[idx].1 {
                    Value::Vector3(old) => {
                        if *old != target {
                            changed_mask |= bit;
                        }
                        *old = target;
                    }
                    stored => {
                        let val = Value::Vector3(target);
                        let same = match &*stored {
                            Value::Nil => false,
                            old => old.same(&val),
                        };
                        *stored = val;
                        if !same {
                            changed_mask |= bit;
                        }
                    }
                },
                Err(idx) => {
                    let val = Value::Vector3(target);
                    let same = self.defaults.get(class, name).is_some_and(|old| old.same(&val));
                    props.insert(idx, (name, val));
                    if !same {
                        changed_mask |= bit;
                    }
                }
            }
        };

        write_vec3(vel_name, part_velocity, MOTION_VELOCITY);
        if let Some(name) = asm_lin {
            write_vec3(name, linear, MOTION_ASSEMBLY_LINEAR);
        }
        if let Some(name) = asm_ang {
            write_vec3(name, omega, MOTION_ASSEMBLY_ANGULAR);
        }
        if let Some(name) = rot_vel {
            write_vec3(name, omega, MOTION_ROT_VELOCITY);
        }

        if changed_mask != 0 {
            let changes = changed_mask.count_ones();
            instance.version = instance.version.wrapping_add(changes);
            let indexed = instance.flags & flags::INDEXED != 0;
            self.write_version = self.write_version.wrapping_add(u64::from(changes));
            if !self.rig_watch.is_empty() {
                if changed_mask & MOTION_CFRAME != 0 {
                    self.touch_rigs_for_property(id, cframe_name);
                }
                if changed_mask & MOTION_VELOCITY != 0 {
                    self.touch_rigs_for_property(id, vel_name);
                }
                if changed_mask & MOTION_ASSEMBLY_LINEAR != 0
                    && let Some(name) = asm_lin
                {
                    self.touch_rigs_for_property(id, name);
                }
                if changed_mask & MOTION_ASSEMBLY_ANGULAR != 0
                    && let Some(name) = asm_ang
                {
                    self.touch_rigs_for_property(id, name);
                }
                if changed_mask & MOTION_ROT_VELOCITY != 0
                    && let Some(name) = rot_vel
                {
                    self.touch_rigs_for_property(id, name);
                }
            }
            if indexed {
                self.note_written_inner(id, false);
            }
            if !self.world_logs.is_empty() && self.logged_classes.get(class as usize).copied().unwrap_or(false) {
                let home = self.home(id);
                self.log_world(home, id, true);
            }
        }

        (changed_mask, part_velocity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A subtree's shape mark: an instance's is never earlier than a descendant's, also when a subtree marked while it was
    /// detached is attached under instances marked before (its marks say nothing of its new ancestors); an epoch moved on leaves
    /// every mark earlier than it, and only what changes after is marked in it.
    #[test]
    fn shape_marks_reach_every_ancestor_of_what_changed() {
        let reflection = Reflection::shared().unwrap();
        let folder = reflection.class_id("Folder").unwrap();
        let mut dom = Dom::default();
        let root = dom.create(&reflection, folder);
        let map = dom.create(&reflection, folder);
        dom.attach(map, root);
        let inside = dom.create(&reflection, folder);
        dom.attach(inside, map);
        let epoch = dom.next_shape_epoch();
        for id in [root, map, inside] {
            assert!(dom.shape_mark(id) < epoch, "nothing changed since the epoch moved on");
        }
        // a subtree built while detached (its root marked in this epoch), then attached below `inside`
        let detached = dom.create(&reflection, folder);
        let leaf = dom.create(&reflection, folder);
        dom.attach(leaf, detached);
        assert_eq!(dom.shape_mark(detached), epoch);
        dom.attach(detached, inside);
        for id in [root, map, inside, detached] {
            assert_eq!(dom.shape_mark(id), epoch, "an ancestor of what was attached");
        }
        // a detach marks its old parent and up; a class change the instance and up; a reorder the parent and up
        let epoch = dom.next_shape_epoch();
        dom.detach(leaf);
        assert!([detached, inside, map, root].iter().all(|&id| dom.shape_mark(id) == epoch));
        let epoch = dom.next_shape_epoch();
        let model = reflection.class_id("Model").unwrap();
        dom.set_class(&reflection, inside, model);
        assert_eq!((dom.shape_mark(inside), dom.shape_mark(root), dom.shape_mark(detached)), (epoch, epoch, epoch - 1));
        let epoch = dom.next_shape_epoch();
        let other = dom.create(&reflection, folder);
        dom.attach(other, map);
        let epoch_after = dom.next_shape_epoch();
        dom.lead_children(map, &[other]);
        assert_eq!((dom.shape_mark(map), dom.shape_mark(root), dom.shape_mark(inside)), (epoch_after, epoch_after, epoch - 1));
        // a freed slot made again is marked anew
        dom.detach(other);
        dom.free(other);
        let epoch = dom.next_shape_epoch();
        let again = dom.create(&reflection, folder);
        assert_eq!(dom.shape_mark(again), epoch);
        assert_eq!(dom.shape_mark(other), u32::MAX, "a stale id reads as changed");
    }

    /// The engines of one thread that use the process's shared reflection share one table of class defaults, each
    /// class's computed once and equal to what an engine alone computes; another thread has its own table.
    #[test]
    fn a_threads_engines_share_the_shared_reflections_class_defaults() {
        let reflection = Reflection::shared().unwrap();
        let part = reflection.class_id("Part").unwrap();
        let frame = reflection.class_id("Frame").unwrap();
        let (mut first, mut second) = (Defaults::default(), Defaults::default());
        first.ensure(&reflection, part);
        second.ensure(&reflection, frame);
        second.ensure(&reflection, part);
        let table = |defaults: &Defaults| Rc::as_ptr(defaults.shared.as_ref().expect("bound to the thread's table"));
        assert_eq!(table(&first), table(&second));
        for class in [part, frame] {
            let alone = class_defaults(&reflection, class);
            assert!(alone.len() > 10);
            for (name, value) in &alone {
                let shared = second.get(class, *name).unwrap_or_else(|| panic!("no default for {}", reflection.name(*name)));
                assert_eq!(format!("{shared:?}"), format!("{value:?}"), "{}", reflection.name(*name));
            }
            let held = first.get(class, *alone.keys().next().unwrap());
            // (a class the first table never ensured itself: the thread's table answers once any engine made one)
            assert_eq!(held.is_some(), true);
        }
        // the values are the same blocks: computed once for the thread
        let transparency = reflection.name_id("Transparency").unwrap();
        assert!(std::ptr::eq(first.get(part, transparency).unwrap(), second.get(part, transparency).unwrap()));
        // another thread: a table of its own
        let here = table(&first) as usize;
        let there = std::thread::spawn(move || {
            let reflection = Reflection::shared().unwrap();
            let mut defaults = Defaults::default();
            defaults.ensure(&reflection, reflection.class_id("Part").unwrap());
            Rc::as_ptr(defaults.shared.as_ref().unwrap()) as usize
        })
        .join()
        .unwrap();
        assert_ne!(here, there);
        // a reflection of a host's own: a table of the engine's own
        let own = Reflection::load().unwrap();
        let mut defaults = Defaults::default();
        defaults.ensure(&own, own.class_id("Part").unwrap());
        assert!(defaults.shared.is_none());
        assert!(defaults.get(own.class_id("Part").unwrap(), own.name_id("Transparency").unwrap()).is_some());
    }

    /// Every instance holds the parts few instances have (attributes, tags, a script's source, signals, callbacks, what
    /// a model file held unmodelled) as one pointer to a block of 64 bytes made when one of them is first written, and
    /// its place in the Studio snapshot in four bytes: 112 bytes an instance (it was 176 with each of them in the
    /// instance, and 248 before they were a pointer each). One that has them holds 176 in all, as before.
    #[test]
    fn an_instance_is_112_bytes() {
        assert_eq!((std::mem::size_of::<Instance>(), std::mem::size_of::<Cold>()), (112, 64));
        let reflection = Reflection::shared().unwrap();
        let mut dom = Dom::new();
        let part = dom.create(&reflection, reflection.class_id("Part").unwrap());
        // read, an instance's rarely held parts are empty and make no block
        let instance = dom.at(part);
        assert!(instance.cold().tags.is_empty() && instance.cold().attributes.is_empty() && instance.cold().callbacks.is_empty());
        assert!(instance.cold().script.is_none() && instance.cold().signals.is_none() && instance.cold().unmodeled.is_none());
        assert_eq!(instance.studio_node(), StudioNode::Unknown);
        assert!(!instance.has_cold());
        // written, they are the instance's own
        dom.at_mut(part).cold_mut().tags.push(Str::from("T"));
        dom.at_mut(part).set_studio_node(StudioNode::Node(7));
        let other = dom.create(&reflection, reflection.class_id("Part").unwrap());
        assert_eq!((dom.at(part).cold().tags.len(), dom.at(other).cold().tags.len()), (1, 0));
        assert_eq!((dom.at(part).studio_node(), dom.at(other).studio_node()), (StudioNode::Node(7), StudioNode::Unknown));
        dom.at_mut(other).set_studio_node(StudioNode::None);
        assert_eq!(dom.at(other).studio_node(), StudioNode::None);
        assert!(dom.at(part).has_cold() && !dom.at(other).has_cold());
        // nothing set makes no block; something does, and nothing set after it clears it
        let third = dom.create(&reflection, reflection.class_id("Part").unwrap());
        let instance = dom.at_mut(third);
        instance.set_attributes(Attributes::default());
        instance.set_tags(ThinVec::default());
        instance.set_script(None);
        instance.set_callbacks(ThinVec::default());
        instance.set_unmodeled(None);
        instance.set_source(None);
        instance.set_pinned_hash(Some(1));
        assert!(!instance.has_cold());
        instance.set_tags(vec![Str::from("T")].into());
        assert!(instance.has_cold() && instance.cold().tags.len() == 1);
        instance.set_tags(ThinVec::default());
        assert!(instance.cold().tags.is_empty());
    }

    #[test]
    fn tree_queries_and_defaults() {
        let reflection = Reflection::shared().unwrap();
        let mut dom = Dom::new();
        let frame_class = reflection.class_id("Frame").unwrap();
        let root = dom.create(&reflection, reflection.class_id("Folder").unwrap());
        let a = dom.create(&reflection, frame_class);
        let b = dom.create(&reflection, frame_class);
        let c = dom.create(&reflection, frame_class);
        assert_eq!(dom.at(a).serial, 2);
        dom.attach(a, root);
        dom.attach(b, root);
        dom.attach(c, a);
        assert_eq!(dom.descendants(root), vec![a, c, b]);
        assert_eq!(dom.subtree_breadth_first(root), vec![root, a, b, c]);
        assert_eq!(dom.subtree_stack_order(root), vec![root, b, a, c]);
        assert_eq!(dom.subtree_post_order(root), vec![c, a, b, root]);
        assert!(dom.is_descendant_of(c, root) && !dom.is_descendant_of(root, c));
        assert_eq!(dom.full_name(&reflection, c), "Folder.Frame.Frame");
        dom.detach(a);
        assert_eq!(dom.children_of(root).to_vec(), [b]);
        assert_eq!(dom.parent_of(a), None);
        // Defaults: the dump's Frame defaults
        let visible = dom.raw_get(a, K::Visible as NameId).unwrap();
        assert_eq!(visible.as_bool(), Some(true));
        assert_eq!(dom.number(a, K::ZIndex as NameId), Some(1.0));
        dom.at_mut(a).store(K::Visible as NameId, Value::Nil);
        assert!(dom.raw_get(a, K::Visible as NameId).is_none());
        // BindableFunction's recorded Name default differs from its class name
        let function = dom.create(&reflection, reflection.class_id("BindableFunction").unwrap());
        assert_eq!(dom.at(function).name.as_bytes(), b"Function");
    }

    /// The homes the dom keeps (the nearest WorldRoot or JointsService ancestor) are each instance's as a walk up the tree finds
    /// it, after every kind of change the tree takes: instances made under others, moved (`reparent`, as set_parent moves them,
    /// and `attach` / `detach`), moved into and out of WorldModels and JointsService and between chains 2,000 deep, put in
    /// another's place (`replace_child` after the children were handed over, as a project mount does), freed and made again in
    /// the same slot, and given a WorldRoot's class or a Folder's where they stand (`set_class`, a placeholder revealed); homes
    /// kept from a tree that already existed too. What is above each instance's home (the outermost home and how many homes:
    /// [`Dom::homes_above`]) is what the walk finds as well, through chains of WorldModels 200 deep moved into and out of the
    /// Workspace and each other. Whether an instance is below one of them, read from the homes, is what the walk says too, and
    /// each change of a weld's home is in the log of the classes logged ([`Dom::log_homes`]).
    #[test]
    fn homes_are_what_a_walk_up_the_tree_finds() {
        let reflection = Reflection::shared().unwrap();
        let class = |name: &str| reflection.class_id(name).unwrap();
        let (world_root, joints_service) = (class("WorldRoot"), class("JointsService"));
        let homes: Vec<bool> = reflection.classes.iter().enumerate().map(|(id, info)| info.is_a(world_root) || id == joints_service as usize).collect();
        let is_home = |dom: &Dom, id: InstanceId| homes[dom.at(id).class as usize];
        let walked = |dom: &Dom, id: InstanceId| {
            let mut current = dom.at(id).parent;
            while let Some(node) = current {
                if is_home(dom, node) {
                    return Some(node);
                }
                current = dom.at(node).parent;
            }
            None
        };
        let walked_above = |dom: &Dom, id: InstanceId| {
            let (mut above, mut current) = (Above::default(), dom.at(id).parent);
            while let Some(node) = current {
                if is_home(dom, node) {
                    above = Above { top: Some(node), homes: above.homes + 1 };
                }
                current = dom.at(node).parent;
            }
            above
        };
        let mut dom = Dom::new();
        let game = dom.create(&reflection, class("DataModel"));
        let workspace = dom.create(&reflection, class("Workspace"));
        dom.attach(workspace, game);
        let service = dom.create(&reflection, class("JointsService"));
        dom.attach(service, game);
        let storage = dom.create(&reflection, class("ReplicatedStorage"));
        dom.attach(storage, game);
        let mut live = vec![game, workspace, service, storage];
        // a tree made before the homes were kept
        let early = dom.create(&reflection, class("Part"));
        dom.attach(early, workspace);
        live.push(early);
        dom.keep_homes(homes.clone());
        let check = |dom: &Dom, live: &[InstanceId], step: &str| {
            for &id in live {
                assert_eq!(dom.home(id), walked(dom, id), "{step}: the home of {}", dom.full_name(&reflection, id));
                assert_eq!(dom.homes_above(id), walked_above(dom, id), "{step}: what is above {}", dom.full_name(&reflection, id));
            }
        };
        check(&dom, &live, "kept from the start");
        // each weld whose home changed is in the log, whatever changed it: one missing from it since the last look has the home
        // it had then (a new one none)
        let weld = class("Weld");
        dom.log_homes((0..reflection.classes.len()).map(|id| id == weld as usize).collect());
        let mut seen: std::collections::HashMap<InstanceId, Option<InstanceId>> = std::collections::HashMap::new();
        let mut check_log = |dom: &mut Dom, live: &[InstanceId], step: &str| {
            let logged: std::collections::HashSet<InstanceId> = dom.take_home_log().expect("the log kept every change").into_iter().collect();
            for &id in live.iter().filter(|&&id| dom.at(id).class == weld) {
                if !logged.contains(&id) {
                    assert_eq!(seen.get(&id).copied().flatten(), dom.home(id), "{step}: {} changed home unlogged", dom.full_name(&reflection, id));
                }
                seen.insert(id, dom.home(id));
            }
        };
        // whether each is below the Workspace, JointsService or a WorldModel, read from the homes (is_descendant_of_home), is what
        // the walk up the tree says; a stale ancestor is below nothing
        // (and below the WorldModels of the nested chains, at their top, in their middle and at their bottom)
        let check_below = |dom: &Dom, live: &[InstanceId], worlds: &[InstanceId], stale: Option<InstanceId>, step: &str| {
            let ancestors: Vec<InstanceId> = std::iter::once(workspace)
                .chain(live.iter().copied().filter(|&id| id != workspace && is_home(dom, id)).take(3))
                .chain(worlds.iter().copied().filter(|&id| dom.get(id).is_some() && is_home(dom, id)))
                .chain(stale)
                .collect();
            for &id in live {
                for &ancestor in &ancestors {
                    assert_eq!(dom.is_descendant_of_home(id, ancestor), dom.is_descendant_of(id, ancestor), "{step}: whether {} is below {ancestor:?}", dom.full_name(&reflection, id));
                }
            }
        };
        check_below(&dom, &live, &[], None, "kept from the start");
        // two chains 2,000 deep, one in the Workspace, one in storage
        let deep = |dom: &mut Dom, live: &mut Vec<InstanceId>, top: InstanceId| {
            let mut at = top;
            for _ in 0..2000 {
                let folder = dom.create(&reflection, class("Folder"));
                dom.attach(folder, at);
                live.push(folder);
                at = folder;
            }
            at
        };
        let deep_in_world = deep(&mut dom, &mut live, workspace);
        let deep_in_storage = deep(&mut dom, &mut live, storage);
        // and two chains of WorldModels nested 200 deep, one in the Workspace, one in storage
        let nested = |dom: &mut Dom, live: &mut Vec<InstanceId>, top: InstanceId| {
            let mut chain = Vec::new();
            let mut at = top;
            for _ in 0..200 {
                let world = dom.create(&reflection, class("WorldModel"));
                dom.attach(world, at);
                live.push(world);
                chain.push(world);
                at = world;
            }
            chain
        };
        let nested_in_world = nested(&mut dom, &mut live, workspace);
        let nested_in_storage = nested(&mut dom, &mut live, storage);
        let worlds = [nested_in_world[0], nested_in_world[100], nested_in_world[199], nested_in_storage[0], nested_in_storage[100], nested_in_storage[199]];
        let bottoms = [deep_in_world, deep_in_storage, nested_in_world[199], nested_in_storage[199]];
        check(&dom, &live, "the chains");
        check_below(&dom, &live, &worlds, None, "the chains");
        assert_eq!(dom.homes_above(nested_in_world[199]), Above { top: Some(workspace), homes: 200 });
        assert_eq!(dom.homes_above(nested_in_storage[199]), Above { top: Some(nested_in_storage[0]), homes: 199 });
        let mut stale = None;
        let kinds = ["Folder", "Part", "Model", "WorldModel", "Weld", "Folder", "Part"];
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        for round in 0..3000 {
            let pick = |next: &mut dyn FnMut(usize) -> usize, live: &[InstanceId]| live[next(live.len())];
            match next(8) {
                // made under a live instance (the chains' bottoms often)
                0 | 1 => {
                    let made = dom.create(&reflection, class(kinds[next(kinds.len())]));
                    let parent = match next(3) {
                        0 => bottoms[next(bottoms.len())],
                        1 => bottoms[next(2)],
                        _ => pick(&mut next, &live),
                    };
                    dom.attach(made, parent);
                    live.push(made);
                }
                // moved under another (never into itself), or out of the tree
                2..=4 => {
                    let moved = pick(&mut next, &live[4..]);
                    let target = if next(10) == 0 { None } else { Some(pick(&mut next, &live)) };
                    if target.is_some_and(|target| target == moved || dom.is_descendant_of(target, moved)) {
                        continue;
                    }
                    if next(2) == 0 {
                        dom.reparent(moved, target);
                    } else {
                        dom.detach(moved);
                        if let Some(target) = target {
                            dom.attach(moved, target);
                        }
                    }
                }
                // put in another's place, its children handed over first
                5 => {
                    let old = pick(&mut next, &live[4..]);
                    let Some(parent) = dom.at(old).parent.filter(|_| !bottoms.contains(&old)) else { continue };
                    let new = dom.create(&reflection, class(kinds[next(kinds.len())]));
                    dom.hand_children(old, new);
                    dom.replace_child(parent, old, new);
                    live.push(new);
                }
                // a leaf taken out and freed (its slot is made again)
                6 => {
                    let index = 5 + next(live.len() - 5);
                    let leaf = live[index];
                    if !dom.at(leaf).children.is_empty() || bottoms.contains(&leaf) {
                        continue;
                    }
                    dom.detach(leaf);
                    dom.free(leaf);
                    live.swap_remove(index);
                    stale = Some(leaf);
                }
                // given another class where it stands
                _ => {
                    let id = pick(&mut next, &live[5..]);
                    let to = if is_home(&dom, id) { "Folder" } else { "WorldModel" };
                    dom.set_class(&reflection, id, class(to));
                }
            }
            if round % 100 == 0 {
                check(&dom, &live, &format!("round {round}"));
            }
            if round % 20 == 0 {
                check_log(&mut dom, &live, &format!("round {round}"));
            }
            if round % 500 == 0 {
                check_below(&dom, &live, &worlds, stale, &format!("round {round}"));
            }
        }
        check(&dom, &live, "the end");
        check_log(&mut dom, &live, "the end");
        check_below(&dom, &live, &worlds, stale, "the end");
        // a JointsService between: its own home is none, those below it have it
        let weld = dom.create(&reflection, class("Weld"));
        dom.attach(weld, service);
        assert_eq!((dom.home(weld), dom.home(service)), (Some(service), None));
    }

    /// A child is found by name as a search of its parent's list finds it, with the count of names the search compares,
    /// while the lists grow wide, shrink below the width an index is kept from and grow again: children made under
    /// names many of them share, taken out from anywhere (the last child then moves into the place), freed, renamed,
    /// given another class (a default name changes), moved between parents, lists put in another order, and a parent
    /// replaced with its whole list. Most finds are answered from an index (each is checked against the search).
    #[test]
    fn a_wide_parents_children_are_found_by_name_as_a_search_finds_them() {
        let reflection = Reflection::shared().unwrap();
        let (folder, frame) = (reflection.class_id("Folder").unwrap(), reflection.class_id("Frame").unwrap());
        let name = K::Name as NameId;
        let mut dom = Dom::new();
        let root = dom.create(&reflection, folder);
        let mut parents: Vec<InstanceId> = (0..3)
            .map(|_| {
                let parent = dom.create(&reflection, folder);
                dom.attach(parent, root);
                parent
            })
            .collect();
        let mut seed = 0x5eed_0005u64;
        let mut next = move |limit: usize| {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            (seed.wrapping_mul(0x2545_f491_4f6c_dd1d) % limit as u64) as usize
        };
        let names: Vec<Str> = (0..40).map(|number| Str::from(format!("N{number}"))).collect();
        let searched = |dom: &Dom, parent: InstanceId, name: &[u8]| {
            let children = dom.at(parent).children.slice();
            match children.iter().position(|&child| dom.at(child).name.as_bytes() == name) {
                Some(place) => (Some(children[place]), place + 1),
                None => (None, children.len()),
            }
        };
        let indexed_before = INDEXED_FINDS.with(std::cell::Cell::get);
        let (mut widest, mut finds) = (0, 0u64);
        for round in 0..90_000 {
            let at = next(3);
            let parent = parents[at];
            let count = dom.at(parent).children.len();
            widest = widest.max(count);
            // (the lists grow, hold and shrink in turn)
            let (make, take) = match (round / 3000) % 3 {
                0 => (22, 6),
                1 => (10, 10),
                _ => (3, 24),
            };
            let roll = next(100);
            if roll < make {
                let child = dom.create(&reflection, if next(9) == 0 { frame } else { folder });
                // (one in five keeps its class's name)
                if next(5) > 0 {
                    dom.exchange(child, name, Value::String(names[next(names.len())].clone()));
                    dom.refresh_name(&reflection, child);
                }
                dom.attach(child, parent);
            } else if roll < make + take {
                if count > 0 {
                    let child = dom.at(parent).children.slice()[match next(4) {
                        0 => 0,
                        1 => count - 1,
                        _ => next(count),
                    }];
                    if next(3) == 0 {
                        dom.reparent(child, Some(parents[(at + 1) % 3]));
                    } else {
                        dom.detach(child);
                        dom.free(child);
                    }
                }
            } else if roll < make + take + 8 {
                if count > 0 {
                    let child = dom.at(parent).children.slice()[next(count)];
                    match next(4) {
                        0 => {
                            let to = if dom.at(child).class == folder { frame } else { folder };
                            dom.set_class(&reflection, child, to);
                        }
                        _ => {
                            dom.exchange(child, name, Value::String(names[next(names.len())].clone()));
                            dom.refresh_name(&reflection, child);
                        }
                    }
                }
            } else if roll < make + take + 9 && round % 7 == 0 {
                match next(2) {
                    0 => {
                        let mut order = dom.at(parent).children.to_vec();
                        order.reverse();
                        dom.reorder_children(parent, &order);
                    }
                    _ => {
                        let new = dom.create(&reflection, folder);
                        dom.hand_children(parent, new);
                        dom.replace_child(root, parent, new);
                        dom.free(parent);
                        parents[at] = new;
                    }
                }
            } else {
                let wanted: &[u8] = match next(46) {
                    40 => b"Folder",
                    41 => b"Frame",
                    42..=45 => b"Nobody",
                    number => names[number].as_bytes(),
                };
                // (several finds in a row, as a script looks things up: what an index is built for)
                for _ in 0..1 + next(3) {
                    assert_eq!(dom.find_child_counting(parent, wanted), searched(&dom, parent, wanted), "round {round}: {:?} among {count}", Str::new(wanted));
                    assert_eq!(dom.find_child(parent, wanted), searched(&dom, parent, wanted).0);
                    finds += 2;
                }
            }
        }
        let indexed = INDEXED_FINDS.with(std::cell::Cell::get) - indexed_before;
        assert!(widest > 300, "lists as wide as {widest}");
        assert!(indexed > finds / 2, "{indexed} of {finds} finds were answered from an index");
    }

    /// Each instance's children are in the order a client keeps them in (GetChildren's) and each child at its place in its parent's
    /// list, after 20,000 random makes under four parents, removals from the start, the end and anywhere (`detach`, and `reparent`
    /// to one of the four), replacements in place (`hand_children`, then `replace_child`), frees, re-attaches, lists put in another
    /// order (`reorder_children`), and a parent put in another's place with its whole list. A model list changed by a client's own
    /// rules (Studio 0.747: out of a list of more than 20 its last child takes the removed one's place, out of a shorter one the gap
    /// closes, a last child is dropped) holds the same children in the same order, and each removal's count of the places a
    /// client's search passes is where the child was (none for the last).
    #[test]
    fn children_keep_a_clients_order_and_their_places_as_they_come_and_go() {
        let reflection = Reflection::shared().unwrap();
        let folder = reflection.class_id("Folder").unwrap();
        let mut dom = Dom::new();
        let root = dom.create(&reflection, folder);
        // (by parent: the order a client keeps them in)
        let mut parents = Vec::new();
        let mut order: FxHashMap<InstanceId, Vec<InstanceId>> = FxHashMap::default();
        for _ in 0..4 {
            let parent = dom.create(&reflection, folder);
            dom.attach(parent, root);
            parents.push(parent);
            order.insert(parent, Vec::new());
        }
        // a client's removal: where the child was in its order (none for the last), its order changed as the client changes it
        let client_take = |list: &mut Vec<InstanceId>, child: InstanceId| {
            let at = list.iter().position(|&id| id == child).expect("in the client's order");
            if at + 1 == list.len() {
                list.pop();
                0
            } else if list.len() <= 20 {
                list.remove(at);
                at
            } else {
                list.swap_remove(at);
                at
            }
        };
        let check = |dom: &Dom, order: &FxHashMap<InstanceId, Vec<InstanceId>>, parents: &[InstanceId], step: &str| {
            for &parent in parents {
                let children = &dom.at(parent).children;
                let listed = &order[&parent];
                assert_eq!(&children.to_vec(), listed, "{step}: the children in a client's order");
                assert!(children.iter().rev().eq(listed.iter().rev()), "{step}: and backwards");
                assert_eq!(children.slice(), &listed[..], "{step}: as a slice");
                assert_eq!((children.len(), children.is_empty(), children.first(), children.last()), (listed.len(), listed.is_empty(), listed.first(), listed.last()), "{step}: the count and ends");
                for (place, &child) in children.iter().enumerate() {
                    assert_eq!((dom.sibling_place(child) as usize, dom.at(child).parent), (place, Some(parent)), "{step}: a child at its place");
                }
            }
        };
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        let mut loose = Vec::new();
        let (mut swapped, mut closed, mut lasts, mut reordered) = (0, 0, 0, 0);
        for round in 0..20_000 {
            let parent = parents[next(parents.len())];
            let len = order[&parent].len();
            // (the first list grows long; the others stay about 20 long, where a client's way of taking one out changes)
            let op = if parent != parents[0] && len >= 24 { 4 } else { next(10) };
            match op {
                // made under one (the first gets the most)
                0..=3 => {
                    let parent = if next(3) == 0 { parents[0] } else { parent };
                    let made = dom.create(&reflection, folder);
                    dom.attach(made, parent);
                    order.get_mut(&parent).unwrap().push(made);
                }
                // one taken out: the first, the last or any; out of the tree, or to one of the four (itself included: to its end)
                4..=6 if len > 0 => {
                    let at = match next(3) {
                        0 => 0,
                        1 => len - 1,
                        _ => next(len),
                    };
                    let child = order[&parent][at];
                    let to = if next(2) == 0 { None } else { Some(parents[next(parents.len())]) };
                    let searched = if to.is_none() && next(2) == 0 { dom.detach(child) } else { dom.reparent(child, to) };
                    let list = order.get_mut(&parent).unwrap();
                    let (before, last) = (list.len(), list.last() == Some(&child));
                    assert_eq!(searched, client_take(list, child), "round {round}: the places a client's search passes");
                    match () {
                        _ if last => lasts += 1,
                        _ if before <= 20 => closed += 1,
                        _ => swapped += 1,
                    }
                    match to {
                        Some(to) => order.get_mut(&to).unwrap().push(child),
                        None => loose.push(child),
                    }
                }
                // one put in another's place, what it holds handed over
                7 if len > 0 => {
                    let at = next(len);
                    let old = order[&parent][at];
                    let new = dom.create(&reflection, folder);
                    dom.hand_children(old, new);
                    dom.replace_child(parent, old, new);
                    order.get_mut(&parent).unwrap()[at] = new;
                    loose.push(old);
                }
                // one out of the tree freed (its slot is made again), or attached again
                8 if !loose.is_empty() => {
                    let id = loose.swap_remove(next(loose.len()));
                    if next(2) == 0 {
                        dom.free(id);
                    } else {
                        dom.attach(id, parent);
                        order.get_mut(&parent).unwrap().push(id);
                    }
                }
                // a list put in another order, a permutation of it
                9 if round % 25 == 5 && len > 1 => {
                    let mut shuffled = order[&parent].clone();
                    for at in (1..shuffled.len()).rev() {
                        shuffled.swap(at, next(at + 1));
                    }
                    dom.reorder_children(parent, &shuffled);
                    reordered += 1;
                    order.insert(parent, shuffled);
                }
                // a parent put in another's place with its whole list, the old one freed
                9 if round % 25 == 0 => {
                    let index = next(parents.len());
                    let old = parents[index];
                    let new = dom.create(&reflection, folder);
                    dom.hand_children(old, new);
                    dom.replace_child(root, old, new);
                    dom.free(old);
                    parents[index] = new;
                    let listed = order.remove(&old).unwrap();
                    order.insert(new, listed);
                }
                _ => {}
            }
            if round % 50 == 0 {
                check(&dom, &order, &parents, &format!("round {round}"));
            }
        }
        check(&dom, &order, &parents, "the end");
        assert!(swapped > 1000 && closed > 300 && lasts > 1000, "each of the client's ways was taken: {swapped} {closed} {lasts}");
        assert!(reordered > 20, "lists put in another order: {reordered}");
        assert!(order[&parents[0]].len() > 1000, "a long list: {}", order[&parents[0]].len());
    }

    /// Taking out a child costs the same host time wherever it is in its parent's list and however long the list is: 30,000 taken
    /// out of a Folder of 1,000,000 Folders (10,000 from the start, each the first then, 10,000 from the middle, 10,000 from the
    /// end, each the last then) take well under 0.2 s (looking for each in the list and closing the gap took 7.1 s), and the rest are
    /// in a client's order (each taken one's place given to the last child).
    #[test]
    fn taking_out_a_child_costs_the_same_host_time_wherever_it_is() {
        let reflection = Reflection::shared().unwrap();
        let folder = reflection.class_id("Folder").unwrap();
        let mut dom = Dom::new();
        let holder = dom.create(&reflection, folder);
        let count = 1_000_000;
        let made: Vec<InstanceId> = (0..count)
            .map(|_| {
                let id = dom.create(&reflection, folder);
                dom.attach(id, holder);
                id
            })
            .collect();
        // (the first then: whatever holds the first place when it is taken)
        let mut model: Vec<usize> = (0..count).collect();
        let mut at: Vec<usize> = (0..count).collect();
        let mut taken: Vec<usize> = Vec::with_capacity(30_000);
        let mut take = |model: &mut Vec<usize>, index: usize| {
            let place = at[index];
            model.swap_remove(place);
            if let Some(&moved) = model.get(place) {
                at[moved] = place;
            }
        };
        for _ in 0..10_000 {
            let first = model[0];
            taken.push(first);
            take(&mut model, first);
        }
        for k in 0..10_000 {
            let index = if k % 2 == 0 { count / 2 + k / 2 } else { count / 2 - 1 - k / 2 };
            taken.push(index);
            take(&mut model, index);
        }
        for _ in 0..10_000 {
            let last = *model.last().unwrap();
            taken.push(last);
            take(&mut model, last);
        }
        let started = std::time::Instant::now();
        for &index in &taken {
            dom.detach(made[index]);
        }
        let took = started.elapsed().as_secs_f64();
        assert!(took < 0.2, "30,000 children taken out of 1,000,000 in {took:.3} s");
        let rest: Vec<InstanceId> = model.iter().map(|&index| made[index]).collect();
        assert!(dom.children_of(holder).to_vec() == rest, "the rest in a client's order");
    }

    /// A class change that renames an instance (its name was the old class's default) moves the names' version, which a child
    /// lookup's cached answer is stamped with; one that keeps its name (stored, or the same default) does not
    #[test]
    fn a_class_change_that_renames_moves_the_names_version() {
        let reflection = Reflection::shared().unwrap();
        let mut dom = Dom::new();
        let (folder, frame) = (reflection.class_id("Folder").unwrap(), reflection.class_id("Frame").unwrap());
        let unnamed = dom.create(&reflection, folder);
        let before = dom.name_version;
        dom.set_class(&reflection, unnamed, frame);
        assert_eq!(dom.at(unnamed).name.as_bytes(), b"Frame");
        assert_ne!(dom.name_version, before, "renamed from Folder to Frame");
        let named = dom.create(&reflection, folder);
        dom.at_mut(named).store(K::Name as NameId, Value::String(Str::from("Kept")));
        dom.refresh_name(&reflection, named);
        let before = dom.name_version;
        dom.set_class(&reflection, named, frame);
        assert_eq!((dom.at(named).name.as_bytes(), dom.name_version), (&b"Kept"[..], before), "a stored name stays");
        dom.set_class(&reflection, unnamed, frame);
        assert_eq!(dom.name_version, before, "the same class: the same name");
    }

    #[test]
    fn write_part_motion_matches_affine_for_non_finite_and_negative_zero_cframes() {
        use rbx_dom_weak::types::{CFrame, Matrix3, Variant, Vector3};

        let reflection = Reflection::shared().unwrap();
        let part_class = reflection.class_id("Part").unwrap();
        let cf_name = reflection.name_id("CFrame").unwrap();
        let vel_name = reflection.name_id("Velocity").unwrap();
        let asm_lin = reflection.name_id("AssemblyLinearVelocity");
        let asm_ang = reflection.name_id("AssemblyAngularVelocity");
        let rot_vel = reflection.name_id("RotVelocity");

        let cases = [
            // events/invalid-publication PositionX
            (CFrame::new(Vector3::new(f32::NAN, 128.0, 0.0), Matrix3::identity()), glam::Vec3::ZERO),
            // events/invalid-writes X / Y / Z / InfiniteX / MatrixEntry
            (CFrame::new(Vector3::new(f32::NAN, 128.0, 12.0), Matrix3::identity()), glam::Vec3::ZERO),
            (CFrame::new(Vector3::new(24.0, f32::NAN, 12.0), Matrix3::identity()), glam::Vec3::ZERO),
            (CFrame::new(Vector3::new(36.0, 128.0, f32::NAN), Matrix3::identity()), glam::Vec3::ZERO),
            (CFrame::new(Vector3::new(f32::INFINITY, 128.0, 12.0), Matrix3::identity()), glam::Vec3::ZERO),
            (
                CFrame::new(
                    Vector3::new(72.0, 128.0, 12.0),
                    Matrix3::new(Vector3::new(1.0, f32::NAN, 0.0), Vector3::new(0.0, 1.0, 0.0), Vector3::new(0.0, 0.0, 1.0)),
                ),
                glam::Vec3::new(0.25, -0.5, 1.0),
            ),
            // Signed zeros in both position and orientation
            (
                CFrame::new(
                    Vector3::new(-0.0, 1.0, -0.0),
                    Matrix3::new(Vector3::new(1.0, -0.0, 0.0), Vector3::new(-0.0, 1.0, 0.0), Vector3::new(0.0, 0.0, 1.0)),
                ),
                glam::Vec3::ZERO,
            ),
        ];

        for shared in [false, true] {
            for (input, moved) in cases {
                let mut dom = Dom::new();
                let id = dom.create(&reflection, part_class);
                let rc = Rc::new(Variant::CFrame(input));
                let _hold = shared.then(|| Rc::clone(&rc));
                dom.at_mut(id).store(cf_name, Value::Dom(rc));
                let mut spare = None;
                let (mask, _) = dom.write_part_motion::<false>(
                    id,
                    cf_name,
                    vel_name,
                    asm_lin,
                    asm_ang,
                    rot_vel,
                    moved,
                    None,
                    glam::Quat::IDENTITY,
                    None,
                    glam::Vec3::ZERO,
                    glam::Vec3::ZERO,
                    &mut spare,
                );
                let expected = crate::world::frame::from_affine(
                    &(glam::Affine3A::from_translation(moved) * crate::world::frame::to_affine(&input)),
                );
                let got = match dom.raw_get(id, cf_name) {
                    Some(Value::Dom(v)) => match &**v {
                        Variant::CFrame(cf) => *cf,
                        other => panic!("unexpected variant: {other:?}"),
                    },
                    other => panic!("missing CFrame: {other:?}"),
                };
                assert_eq!(mask & MOTION_CFRAME != 0, expected != input, "changed flag mismatch for {input:?} shared={shared}");
                let same_f32 = |a: f32, b: f32| (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits();
                assert!(same_f32(got.position.x, expected.position.x), "x mismatch: got {:?} want {:?}", got.position, expected.position);
                assert!(same_f32(got.position.y, expected.position.y), "y mismatch: got {:?} want {:?}", got.position, expected.position);
                assert!(same_f32(got.position.z, expected.position.z), "z mismatch: got {:?} want {:?}", got.position, expected.position);
                for (gr, er) in [
                    (got.orientation.x, expected.orientation.x),
                    (got.orientation.y, expected.orientation.y),
                    (got.orientation.z, expected.orientation.z),
                ] {
                    assert!(same_f32(gr.x, er.x) && same_f32(gr.y, er.y) && same_f32(gr.z, er.z));
                }
            }
        }
    }
}

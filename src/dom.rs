//! The instance arena: generational ids, class, name, parent, ordered children, properties by
//! interned name, attributes, tags, flags and change versions. Pure data and tree queries; the
//! script-visible semantics (signals, hooks, errors) live in `engine::instance`.

use std::rc::Rc;

use rustc_hash::{FxHashMap, FxHashSet};

use super::{reflection::{ClassId, K, NameId, Reflection}, value::{Str, Value}};

#[doc(hidden)]
pub use r_engine_base::dom::in_base;
use in_base::{
    ChildIndex, INDEXED_FROM, PLACE_UNKNOWN, STUDIO_NONE, STUDIO_UNKNOWN, UNPINNED_CAP, cframe_bits_eq,
    cframe_is_clean, keeps_held, name_key,
};
pub use in_base::{Above, Ancestry, Children, Defaults, InstanceId, InstanceSignals, MOTION_ASSEMBLY_ANGULAR, MOTION_ASSEMBLY_LINEAR, MOTION_CFRAME, MOTION_ROT_VELOCITY, MOTION_VELOCITY, NAME_LIMIT, STARTING_SERIALS, ScriptSource, StudioNode, ThinVec, Watch, WorldLog, cut_name};
#[doc(hidden)]
pub use in_base::{ChildNames, NAME_KEYS_COMPARED, SharedDefaults, assembly_turn, class_defaults, compute_default, shared_defaults, turn_about};

pub use r_engine_base::dom::flags;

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
    /// Explicitly stored properties, sorted by name; `Value::Nil` is a stored nil. Read with [`Instance::props`]; every write
    /// goes through [`Instance::props_mut`] or [`Instance::set_props`], which count it in [`Instance::props_written`]
    #[doc(hidden)]
    pub props: Props,
    pub flags: u16,
    /// Where it sits in the place's Studio hierarchy snapshot ([`Instance::studio_node`]), in four bytes
    studio: u32,
    /// Bumped on every own property / attribute / tag change
    pub version: u32,
    /// Bumped when the child list changes
    pub child_version: u32,
    /// Bumped on every write of the stored properties ([`Instance::props_mut`], [`Instance::set_props`]), a change to scripts
    /// or not (the class default stored where nothing was, an equal value in place of the held one, an engine step's
    /// write): what a cache of the stored properties keys on. [`Instance::version`] is what scripts see change (the work
    /// clock prices a write by it), and stays as it was. Sixteen bits, in the two the instance's layout leaves free (it stays
    /// 112 bytes): a cache keys on it together with `version`, so it holds unless 65,536 writes that changed nothing for
    /// scripts came between two of its reads.
    props_written: u16,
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

impl Instance {
    /// The stored properties ([`Instance::props_mut`] to write them)
    #[inline]
    pub fn props(&self) -> &Props {
        &self.props
    }

    /// The stored properties, to write: counted in [`Instance::props_written`] (the only way to write them besides
    /// [`Instance::set_props`])
    #[inline]
    pub fn props_mut(&mut self) -> &mut Props {
        self.props_written = self.props_written.wrapping_add(1);
        &mut self.props
    }

    /// Replaces the stored properties, counted in [`Instance::props_written`]
    #[inline]
    pub fn set_props(&mut self, props: Props) {
        self.props_written = self.props_written.wrapping_add(1);
        self.props = props;
    }

    /// How many times the stored properties were written ([`Instance::props_mut`], [`Instance::set_props`]): the same count,
    /// the same stored properties
    #[inline]
    pub fn props_written(&self) -> u16 {
        self.props_written
    }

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
        let props = self.props_mut().own_mut();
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
        let props = self.props_mut().own_mut();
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

#[doc(hidden)]
pub mod published;

/// An instance's explicitly stored properties, sorted by name: its own, or, for an instance made of a
/// lazily imported model plan's node and its unchanged copies, the node's, read through the import
/// ([`crate::project::PlanProps`]) until the first write copies them (a bundle's made instances held a
/// vector of ~15-25 values each: ~0.44 GB for the 581k instances the mesh effects scene walks).
pub enum Props {
    Own(Vec<(NameId, Value)>),
    Plan(Rc<crate::project::PlanProps>, u32),
    Published(Box<published::Published>),
    // A write outside the assembly publisher unpacked this part. Keep its
    // normal property vector on subsequent steps to avoid repeated repacking.
    // A second inline Vec would grow Props and every Instance by eight
    // bytes. Box only the vector of a part unpacked by a script write.
    #[allow(clippy::box_collection)]
    Edited(Box<Vec<(NameId, Value)>>),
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
        let lookup = |props: &[(NameId, Value)]| props.binary_search_by_key(&name, |(n, _)| *n).ok();
        match self {
            Props::Own(props) => lookup(props).map(|index| &props[index].1),
            Props::Edited(props) => lookup(props).map(|index| &props[index].1),
            Props::Plan(table, node) => table.get(*node, name),
            Props::Published(p) => p.get(name),
        }
    }

    /// (name, value) of each, sorted by name.
    pub fn iter(&self) -> PropsIter<'_> {
        match self {
            Props::Own(props) => PropsIter::Own(props.iter()),
            Props::Edited(props) => PropsIter::Own(props.iter()),
            Props::Plan(table, node) => PropsIter::Plan(table.iter(*node)),
            Props::Published(p) => PropsIter::Published(p, 0),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Props::Own(props) => props.len(),
            Props::Edited(props) => props.len(),
            Props::Plan(..) => self.iter().count(),
            Props::Published(p) => p.properties.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The values this instance holds a vector of (none while they are read through a plan).
    pub fn capacity(&self) -> usize {
        match self {
            Props::Own(props) => props.capacity(),
            Props::Edited(props) => props.capacity(),
            Props::Plan(..) => 0,
            Props::Published(p) => p.properties.capacity(),
        }
    }

    /// The properties as a vector of its own, to change (a plan node's are copied first).
    #[inline]
    pub fn own_mut(&mut self) -> &mut Vec<(NameId, Value)> {
        if let Props::Published(p) = self {
            *self = Props::Edited(Box::new(p.unpack()));
        }
        if let Props::Plan(..) = self {
            let own: Vec<(NameId, Value)> = self.iter().map(|(name, value)| (name, value.clone())).collect();
            *self = Props::Own(own);
        }
        match self {
            Props::Own(props) => props,
            Props::Edited(props) => props,
            Props::Plan(..) | Props::Published(..) => unreachable!(),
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
    Published(&'a published::Published, usize),
}

impl<'a> Iterator for PropsIter<'a> {
    type Item = (NameId, &'a Value);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            PropsIter::Own(iter) => iter.next().map(|(name, value)| (*name, value)),
            PropsIter::Plan(iter) => iter.next(),
            PropsIter::Published(p, index) => {
                let name = p.properties.get(*index)?.0;
                let value = p.at(*index);
                *index += 1;
                Some((name, value))
            }
        }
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
    /// The script Destroy call under way, by its number ([`Dom::begin_destroy_call`]): what a constraint pass found when that call
    /// took its root out still holds for the moves of the root's descendants the call makes after (world/physics/constraints/
    /// articulated.rs). None between calls.
    pub destroy_call: Option<u64>,
    /// How many script Destroy calls began
    destroy_calls: u64,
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
    #[doc(hidden)]
    pub child_names: std::cell::RefCell<ChildNames>,
}

thread_local! {
    /// Whether an indexed find is checked against the search it stands for (every test's finds are, but a test that
    /// times them)
    pub static VERIFY_CHILD_NAMES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// How many finds this thread's doms answered from an index
    pub static INDEXED_FINDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl Dom {
    /// A script Destroy call begins ([`Dom::destroy_call`]); the call under way before it, to give back to [`Dom::end_destroy_call`]
    pub fn begin_destroy_call(&mut self) -> Option<u64> {
        self.destroy_calls += 1;
        self.destroy_call.replace(self.destroy_calls)
    }

    /// The script Destroy call [`Dom::begin_destroy_call`] began has ended, done or not
    pub fn end_destroy_call(&mut self, outer: Option<u64>) {
        self.destroy_call = outer;
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Trims boot-spike vector capacities and clears lazily rebuilt ancestry/walk caches before
    /// an idle standby process parks. Leaves live instances, generations, and versions unchanged.
    #[doc(hidden)]
    pub fn compact_for_standby(&mut self) {
        if self.slots.capacity() > self.slots.len() + 256 {
            self.slots.shrink_to(self.slots.len() + 256);
        }
        if self.free_slots.capacity() > self.free_slots.len() + 64 {
            self.free_slots.shrink_to_fit();
        }
        {
            let mut ancestry = self.ancestry.borrow_mut();
            ancestry.1.clear();
            ancestry.1.shrink_to_fit();
        }
        if self.home_walk.capacity() > 64 {
            self.home_walk.clear();
            self.home_walk.shrink_to_fit();
        }
        if self.above_walk.capacity() > 64 {
            self.above_walk.clear();
            self.above_walk.shrink_to_fit();
        }
        if self.world_walk.capacity() > 64 {
            self.world_walk.clear();
            self.world_walk.shrink_to_fit();
        }
    }

    /// Whether `id` is one of the harness's own scripts ([`Dom::set_harness_owned`]): its slot's bit, for its live generation (a
    /// word and a bit on a cached require's path, the slot read only for a marked one)
    #[inline]
    #[doc(hidden)]
    pub fn harness_owned(&self, id: InstanceId) -> bool {
        let index = id.index as usize;
        self.harness_owned.get(index >> 6).is_some_and(|word| word & (1u64 << (index & 63)) != 0)
            && self.slots.get(index).is_some_and(|slot| slot.generation == id.generation && slot.instance.is_some())
    }

    /// `id` is one of the harness's own scripts from now on, wherever it goes (lua/modules.rs private_realm)
    #[doc(hidden)]
    pub fn set_harness_owned(&mut self, id: InstanceId) {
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
            props_written: 0,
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
    #[inline]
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

    /// Puts `parent`'s children in `order`, a permutation of them (r-interface replays a place's Studio order: its engine/order.rs), each at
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
        let (bytes, names) = self.full_name_bytes_counted(reflection, id);
        (String::from_utf8(bytes).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()), names)
    }

    /// [`Dom::full_name_counted`] with the names' bytes as they are: a Name cut inside a character (`cut_name`) is no UTF-8, and
    /// what GetFullName reads holds those bytes.
    pub fn full_name_bytes_counted(&self, reflection: &Reflection, id: InstanceId) -> (Vec<u8>, usize) {
        let provider = reflection.class_id("ServiceProvider");
        let is_provider = |node: InstanceId| provider.is_some_and(|class| reflection.class(self.at(node).class).is_a(class));
        // a service provider's own full name is its Name (`game:GetFullName() == game.Name` in a playing client, Studio
        // 0.744: tools/parity/probes/instances.luau); below one, paths start at its child (Studio 0.748: Workspace.Terrain,
        // UserSettings():GetService("UserGameSettings") is "GameSettings", settings().Rendering is "Rendering", while a
        // parentless Folder's Part is "Folder.Part")
        if is_provider(id) {
            return (self.at(id).name.as_bytes().to_vec(), 1);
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
        let mut result = Vec::with_capacity(parts.iter().map(|part| part.len() + 1).sum());
        for (index, part) in parts.iter().rev().enumerate() {
            if index > 0 {
                result.push(b'.');
            }
            result.extend_from_slice(part.as_bytes());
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
                if crate::testing::on() {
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
            let index = ChildIndex::of(parent.generation, instance.child_version, slots.iter().map(|&child| self.at(child).name.as_bytes()));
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
        // (a name past the limit is cut before it is compared with the one held: writing the same long name again is no change)
        let value = match value {
            Value::String(text) if name == K::Name as NameId && text.len() > NAME_LIMIT => Value::String(Str::new(cut_name(text.as_bytes()))),
            value => value,
        };
        let slot = &mut self.slots[id.index as usize];
        assert!(slot.generation == id.generation, "stale instance id");
        let instance = slot.instance.as_mut().expect("stale instance id");
        if value.references_instance() {
            instance.flags |= flags::HOLDS_REFS;
        }
        // (written below only where a value is stored: an equal held value written again stores nothing)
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
                    let old = std::mem::replace(stored, value);
                    instance.props_written = instance.props_written.wrapping_add(1);
                    return (true, old);
                }
                if !keeps_held(&value) {
                    *stored = value;
                    instance.props_written = instance.props_written.wrapping_add(1);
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
                instance.props_written = instance.props_written.wrapping_add(1);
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

impl Dom {
    /// Bulk-publishes a physics step's CFrame and velocity updates for one BasePart with a single
    /// slot lookup, in-place `CFrame`/`Vector3` mutation when unshared, and a single version/log
    /// update. Preserves exact `Dom::exchange` + `Dom::bump_version_of` semantics.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    #[doc(hidden)]
    pub fn write_part_motion<const INVALID_ROTATION: bool>(
        &mut self,
        id: InstanceId,
        cframe_name: NameId,
        vel_name: NameId,
        asm_lin: Option<NameId>,
        asm_ang: Option<NameId>,
        rot_vel: Option<NameId>,
        moved: glam::Vec3,
        single_pose: Option<(glam::Vec3, Option<glam::Mat3>)>,
        turn: glam::Quat,
        centre: Option<glam::Vec3>,
        linear: glam::Vec3,
        omega: glam::Vec3,
        frame_spare: &mut Option<Rc<rbx_dom_weak::types::Variant>>,
        prepared: Option<&glam::Affine3A>,
    ) -> (u8, glam::Vec3) {
        use rbx_dom_weak::types::{self as dom, Variant};

        let slot = &mut self.slots[id.index as usize];
        assert!(slot.generation == id.generation, "stale instance id");
        let instance = slot.instance.as_mut().expect("stale instance id");
        let class = instance.class;
        let mut changed_mask = 0u8;
        if let (Some(transform), Some(c), Some(al), Some(aa), Some(rv)) = (prepared, centre, asm_lin, asm_ang, rot_vel)
            && !INVALID_ROTATION && single_pose.is_none()
            && let Some(values) = instance.props.published([cframe_name, vel_name, al, aa, rv])
        {
            let (changed_mask, velocity) = values.place(transform, c, moved, linear, omega);
            self.motion_changed(id, changed_mask, [cframe_name, vel_name, al, aa, rv]);
            return (changed_mask, velocity);
        }
        // (counted in props_written by motion_changed when something changed)
        let props = instance.props.own_mut();

        // 1. CFrame update (in-place when Rc::strong_count == 1, 3-add translation fast path when !centre)
        let final_frame = |mut cf: dom::CFrame| {
            if let Some((p, basis)) = single_pose {
                cf.position = dom::Vector3::new(p.x, p.y, p.z);
                if let Some(r) = basis {
                    cf.orientation = crate::world::frame::from_affine(&glam::Affine3A::from_mat3(r)).orientation;
                }
            }
            if INVALID_ROTATION {
                let nan = dom::Vector3::new(f32::NAN, f32::NAN, f32::NAN);
                cf.orientation = dom::Matrix3::new(nan, nan, nan);
            }
            cf
        };
        // A turn about `c`.
        let turned = |c: glam::Vec3, cur: glam::Affine3A| {
            let computed;
            let transform = match prepared {
                Some(delta) => delta,
                None => { computed = assembly_turn(c, moved, turn); &computed }
            };
            let target = turn_about(c, moved, transform, cur);
            let r = glam::Vec3::from(target.translation) - (c + moved);
            (target, linear + omega.cross(r))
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
                            let (target, pv) = turned(c, crate::world::frame::to_affine(&old_cf));
                            (crate::world::frame::from_affine(&target), pv)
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
                        Some(c) => turned(c, cur),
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
                    Some(c) => turned(c, cur),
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

        // An absent property never sets its mask bit, so the placeholder name is never visited.
        self.motion_changed(id, changed_mask, [cframe_name, vel_name, asm_lin.unwrap_or(vel_name), asm_ang.unwrap_or(vel_name), rot_vel.unwrap_or(vel_name)]);
        (changed_mask, part_velocity)
    }

    #[inline]
    #[doc(hidden)]
    pub fn motion_changed(&mut self, id: InstanceId, changed_mask: u8, names: [NameId; 5]) {
        if changed_mask != 0 {
            let instance = self.at_mut(id);
            let class = instance.class;
            let changes = changed_mask.count_ones();
            instance.version = instance.version.wrapping_add(changes);
            instance.props_written = instance.props_written.wrapping_add(1);
            let indexed = instance.flags & flags::INDEXED != 0;
            self.write_version = self.write_version.wrapping_add(u64::from(changes));
            if !self.rig_watch.is_empty() {
                for (i, name) in names.into_iter().enumerate() {
                    if changed_mask & (1 << i) != 0 { self.touch_rigs_for_property(id, name); }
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
    }
}

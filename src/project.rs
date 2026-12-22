//! Builds the virtual DataModel (port of `runtime/engine/project.luau`): Studio snapshots and
//! models (.rbxm / .rbxmx through rbx-dom) and filesystem script trees mounted over them (Rojo
//! layout `<root>/<Service>/...`: init.luau, *.server.luau, *.client.luau, init.meta.json,
//! JSON modules, *.model.json models), offline stand-ins for Studio-only packages, and Studio-only
//! placeholders from the place's hierarchy snapshot, created when a script first looks up or lists
//! children.

use std::{
    path::{Path, PathBuf},
    rc::Rc,
};

use rbx_dom_weak::WeakDom;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    ClassId, Engine, InstanceId, K, NameId, Reflection, State,
    dom::{StudioNode, flags},
    instance as core,
    reflection::{EnumItemId, KClass},
    services,
    value::{Str, Value},
};
use ignore_paths::{IgnoreRule, LeftOut};

pub(crate) mod data_files;
pub(crate) mod ignore_paths;
pub mod json_model;
mod localization_csv;
#[cfg(feature = "bundles")]
pub mod model_assets;
pub mod plan;
pub mod received;

pub use plan::{LazyImport, ModelPlan, PlanProps, PlanPropsIter, Unmodeled, before_method, convert_instances, find_unmade, materialize_lazy, materialize_lazy_subtree, materialize_region};

/// A run's own choice of asset manifest bundles to mount, over rur.json `modelAssets` (`rur-native
/// record --assets-at <Service.Path>` / `--assets <prefix>,...`): where they mount (a playing client
/// finds its delivered bundles elsewhere than an edit-mode story) and which (`*`: every bundle).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelAssetsOverride {
    pub mount: Option<String>,
    pub prefixes: Option<Vec<String>>,
    /// What the run is (`ree record` / `ree run`: its harness, place and context): the bundles decoded
    /// ahead are the ones the last run of the same scene imported, not the last run of the mount's
    pub scene: Option<String>,
}

/// Studio hierarchy data and diagnostics of the mounted place.
#[derive(Default)]
pub struct ProjectState {
    #[cfg(feature = "bundles")]
    pub model_assets: model_assets::ModelAssets,
    /// The running client's PlayerGui created in edit mode (init.luau MissingChild)
    pub client_gui: Option<InstanceId>,
    /// Engine.ClientGuiMount (main.luau, rur.json clientGui): mounts what a play-testing client
    /// builds in its PlayerGui (story.rs sets it; lua/globals.rs missing_child runs it once)
    pub client_gui_mount: Option<mlua::Function>,
    /// The PlayerGui was created while a client gui mount was set, and it has not run yet
    pub client_mount_pending: bool,
    studio: Option<Studio>,
    stand_in_sources: FxHashMap<String, Rc<[u8]>>,
    used_placeholders: FxHashSet<InstanceId>,
    pub studio_only_count: u32,
    pub studio_only_used: Vec<String>,
    pub studio_only_gui: Vec<String>,
    pub hierarchy_path: Option<String>,
    /// The Folders the mount made for directories that name no class of their own (no init script, no init.meta.json
    /// className): [`use_studio_hierarchy`] gives each the class the place's hierarchy has at its path
    implicit_dirs: Vec<InstanceId>,
    /// Mounted files' stamps from the project's listing ([`ScanNode::stamps`])
    pub stamps: FxHashMap<String, crate::files::Stamp>,
    /// Plans imported lazily ([`ModelPlan::instantiate_lazy`])
    pub imports: Vec<LazyImport>,
    /// The lazily imported instances whose plan children are not made yet: (import, node)
    pub lazy: FxHashMap<InstanceId, (u32, u32)>,
    /// Instances made of lazy imports so far
    pub lazy_made: u32,
    /// While a lazy import makes everything below instances it made in a world (plan.rs make_level)
    pub making_whole: bool,
    /// The directory listings the mount made, kept when a prepared run will check them again
    /// (record/prepare.rs: Some before the mount)
    pub listings: Option<Vec<Listing>>,
    /// The `globIgnorePaths` of the projects the mount at hand is in ([`mount_directory`] leaves out the entries they name)
    ignored: Option<Rc<[IgnoreRule]>>,
    /// While roots mount over one another ([`begin_root_listings`]): the children each directory's listings made, by the
    /// names of the entries that made them, so that a later root's entries take their places among an earlier root's
    listed: Option<Box<RootListings>>,
    /// The names of what a Rojo tree node's `$path` made below its instance, kept for the node's child nodes: one of those names
    /// is another instance ([`mount_at`], [`RojoNode::beside_path`])
    rojo_made: FxHashMap<InstanceId, FxHashSet<Box<[u8]>>>,
    /// The ids Rojo's Ref attributes name that the mount gave instances: a node's `$id`, a meta file's or a .model.json's `id`
    /// (a later one for an instance over an earlier) ([`resolve_rojo_refs`])
    rojo_ids: Vec<(InstanceId, Box<str>)>,
    /// The instances made holding a `Rojo_Id` or `Rojo_Target_*` attribute ([`resolve_rojo_refs`])
    rojo_refs: Vec<InstanceId>,
}

/// The children the listings of the directories made while roots mount over one another ([`begin_root_listings`]), by the
/// names of the entries that made them, in Rojo's order ([`sort_listing`]). Kept in one arena, so that a directory's listing
/// allocates nothing of its own: a project of two roots lists thousands of directories, nearly all of them once.
#[derive(Default)]
struct RootListings {
    /// Every listing's entries, by its number
    listings: Vec<std::sync::Arc<[String]>>,
    /// (listing, entry index, child): each directory's run in Rojo's order
    made: Vec<(u32, u32, InstanceId)>,
    /// Each directory's run of `made` (start, length)
    runs: FxHashMap<InstanceId, (u32, u32)>,
    /// Lists for a directory's entries while it mounts, one for each directory being mounted on the way down
    spare: Vec<Vec<(u32, InstanceId)>>,
}

thread_local! {
    /// The tables of this thread's last mount over several roots, emptied, for its next one ([`begin_root_listings`]): a
    /// batch's or a service's worker mounts job after job, and every mount made three tables of 400 KiB together, grew
    /// them and handed them to the pool to free
    static SPARE_ROOT_LISTINGS: std::cell::Cell<Option<Box<RootListings>>> = const { std::cell::Cell::new(None) };
}

impl RootListings {
    /// How many directories' runs and listings the tables start with room for: a project of two roots lists thousands
    const DIRECTORIES: usize = 4096;
    /// How many children's entries
    const CHILDREN: usize = 16384;
    /// A mount that grew a table past this many times its first size does not leave it to its thread
    const KEPT_GROWTH: usize = 8;

    /// Empty tables. They are the long-lived heap's (alloc.rs): a thread keeps them across its runs
    fn new() -> Box<Self> {
        crate::alloc::long_lived(|| Box::new(RootListings { runs: FxHashMap::with_capacity_and_hasher(Self::DIRECTORIES, Default::default()), made: Vec::with_capacity(Self::CHILDREN), listings: Vec::with_capacity(Self::DIRECTORIES), spare: Vec::new() }))
    }

    fn name(&self, (listing, index, _): (u32, u32, InstanceId)) -> &str {
        &self.listings[listing as usize][index as usize]
    }

    /// Room for one more listing, one more run and `children` more entries of [`Self::made`], taken from the long-lived
    /// heap where a table has to grow
    fn reserve(&mut self, children: usize) {
        if self.made.capacity() - self.made.len() < children || self.listings.len() == self.listings.capacity() || self.runs.len() == self.runs.capacity() {
            crate::alloc::long_lived(|| {
                self.made.reserve(children);
                self.listings.reserve(1);
                self.runs.reserve(1);
            });
        }
    }

    /// Whether the tables are small enough for their thread to keep
    fn keeps(&self) -> bool {
        // (a map has room for 7/8 of its buckets, twice what was asked for at most)
        self.made.capacity() <= Self::KEPT_GROWTH * Self::CHILDREN && self.listings.capacity() <= Self::KEPT_GROWTH * Self::DIRECTORIES && self.runs.capacity() <= 2 * Self::KEPT_GROWTH * Self::DIRECTORIES
    }
}

/// From here to [`end_root_listings`], directories several roots mount (layout roots, a Rojo project file's tree, data
/// roots) list their children as one listing of all their entries would, in Rojo's order ([`merge_listed`])
pub fn begin_root_listings(engine: &Engine) {
    let listings = SPARE_ROOT_LISTINGS.take().unwrap_or_else(RootListings::new);
    engine.state.borrow_mut().project.listed = Some(listings);
}

/// Ends [`begin_root_listings`]: later mounts (`--mount`, project nodes) put their instances after what is there. The
/// tables stay with this thread, emptied, for its next mount.
pub fn end_root_listings(engine: &Engine) {
    let Some(mut listed) = engine.state.borrow_mut().project.listed.take() else { return };
    // (what is freed is freed on the pool: the mount goes on meanwhile)
    if !listed.keeps() {
        rayon::spawn(move || drop(listed));
        return;
    }
    // A listing the process keeps (a batch's, a service's) only loses a reference here; the entries of one this mount
    // holds the last reference to are freed
    if listed.listings.iter().any(|entries| std::sync::Arc::strong_count(entries) == 1) {
        let entries: Vec<std::sync::Arc<[String]>> = listed.listings.drain(..).collect();
        rayon::spawn(move || drop(entries));
    } else {
        listed.listings.clear();
    }
    listed.made.clear();
    listed.runs.clear();
    // (the lists of the directories on the way down are the run's own heap's)
    listed.spare = Vec::new();
    SPARE_ROOT_LISTINGS.set(Some(listed));
}

/// A directory tree as a mount listed it: what a later [`Listing::unchanged`] compares the directory
/// with now.
pub struct Listing(std::sync::Arc<ScanNode>);

impl Listing {
    /// Whether the directory listed now is as it was: the same entries, of the same kinds, in the same
    /// order, and the same stamps for every file but the Luau sources not in `read` (a source the run
    /// did not read may change: the run reads it later, as it is then).
    pub fn unchanged(&self, read: &FxHashSet<String>) -> bool {
        same_listing(&self.0, &scan(self.0.path.clone()), read)
    }

    pub fn path(&self) -> &str {
        &self.0.path
    }
}

fn same_listing(old: &ScanNode, new: &ScanNode, read: &FxHashSet<String>) -> bool {
    if old.entries != new.entries || old.stamps.len() != new.stamps.len() || old.dirs.len() != new.dirs.len() || old.loops != new.loops {
        return false;
    }
    for (index, entry) in old.entries.iter().enumerate() {
        let path = format!("{}/{entry}", old.path);
        match (old.dirs.get(entry), new.dirs.get(entry)) {
            (Some(old_dir), Some(new_dir)) => {
                if !same_listing(old_dir, new_dir, read) {
                    return false;
                }
            }
            // a link left out still leads where it did (a link has no stamp of its own)
            (None, None) if old.loops.iter().any(|(name, _)| name == entry) => {}
            (None, None) => {
                let (before, now) = (old.stamps.get(index).copied().flatten(), new.stamps.get(index).copied().flatten());
                let source = ends_with_ignore_ascii_case(entry, ".luau") || ends_with_ignore_ascii_case(entry, ".lua");
                if (!source || read.contains(&path)) && (before.is_none() || before != now) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

#[inline]
fn ends_with_ignore_ascii_case(text: &str, suffix: &str) -> bool {
    text.len() >= suffix.len() && text.as_bytes()[text.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

#[inline]
fn starts_with_ignore_ascii_case(text: &str, prefix: &str) -> bool {
    text.len() >= prefix.len() && text.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Keeps `node` when the mount keeps its listings ([`ProjectState::listings`]).
fn keep_listing(engine: &Engine, node: std::sync::Arc<ScanNode>) {
    if let Some(listings) = engine.state.borrow_mut().project.listings.as_mut() {
        listings.push(Listing(node));
    }
}

struct Studio {
    game: InstanceId,
    index: std::sync::Arc<StudioIndex>,
}

const STUDIO_INDEX_MAGIC: &[u8; 8] = b"REESTUD1";
const STUDIO_INDEX_TRAILER: &[u8; 8] = b"ENDSTUD1";
const STUDIO_INDEX_VERSION: u32 = 2;
const STUDIO_INDEX_HEADER_BYTES: usize = 48;
const STUDIO_INDEX_MAX_FILES: usize = 16;

enum StudioBytes {
    Mapped(std::sync::Arc<plan::Mapping>),
    /// 4-byte-aligned owned backing for non-mmap platforms or fallback.
    Owned { words: Box<[u32]>, byte_len: usize },
}

impl StudioBytes {
    fn as_bytes(&self) -> &[u8] {
        match self {
            StudioBytes::Mapped(mapping) => mapping.bytes(),
            StudioBytes::Owned { words, byte_len } => unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), *byte_len) },
        }
    }

    /// Reads `count` little-endian `u32`s starting at 4-byte-aligned byte `offset`.
    #[inline]
    fn u32_slice(&self, offset: usize, count: usize) -> &[u32] {
        let bytes = self.as_bytes();
        debug_assert!(offset % 4 == 0 && offset + count * 4 <= bytes.len());
        #[cfg(target_endian = "little")]
        unsafe {
            std::slice::from_raw_parts(bytes.as_ptr().add(offset).cast::<u32>(), count)
        }
        #[cfg(not(target_endian = "little"))]
        compile_error!("StudioIndex binary layout assumes little-endian")
    }
}

/// A place's Studio hierarchy as the mount reads it: compact 4-byte-aligned CSR + interned class
/// table, mmapped read-only from `<state_dir>/studio/v1-<hash>.studio` so processes share pages
/// without parsing JSON or allocating tens of thousands of per-node Strings/HashMaps.
pub struct StudioIndex {
    bytes: StudioBytes,
    node_count: u32,
    class_count: u32,
    name_bytes_off: usize,
    name_bytes_len: usize,
    name_ends_off: usize,
    class_bytes_off: usize,
    class_bytes_len: usize,
    class_ends_off: usize,
    node_classes_off: usize,
    parents_off: usize,
    child_offsets_off: usize,
    child_nodes_off: usize,
    child_nodes_len: usize,
    stand_ins_off: usize,
    stand_in_count: usize,
}

impl StudioIndex {
    fn align4(value: usize) -> usize {
        (value + 3) & !3
    }

    fn encode(snapshot: &HierarchySnapshot) -> Vec<u8> {
        let nodes = &snapshot.nodes;
        let node_count = nodes.len();
        let mut name_bytes = Vec::with_capacity(node_count * 12);
        let mut name_ends: Vec<u32> = Vec::with_capacity(node_count);
        let mut class_map: FxHashMap<&str, u32> = FxHashMap::default();
        let mut class_bytes = Vec::new();
        let mut class_ends: Vec<u32> = Vec::new();
        let mut node_classes: Vec<u32> = Vec::with_capacity(node_count);
        let mut parents: Vec<u32> = Vec::with_capacity(node_count);
        let mut child_counts: Vec<u32> = vec![0; node_count];
        let mut stand_ins: Vec<u32> = Vec::new();

        for (index, node) in nodes.iter().enumerate() {
            name_bytes.extend_from_slice(node.name.as_bytes());
            name_ends.push(name_bytes.len() as u32);
            let class_idx = match class_map.get(node.class_name.as_str()) {
                Some(&id) => id,
                None => {
                    let id = class_ends.len() as u32;
                    class_bytes.extend_from_slice(node.class_name.as_bytes());
                    class_ends.push(class_bytes.len() as u32);
                    class_map.insert(node.class_name.as_str(), id);
                    id
                }
            };
            node_classes.push(class_idx);
            let parent_1based = match node.parent {
                Some(p) if p >= 0 && (p as usize) < node_count => {
                    child_counts[p as usize] += 1;
                    p as u32 + 1
                }
                _ => 0,
            };
            parents.push(parent_1based);
            if node.class_name == "ModuleScript" && stand_in_file(&node.name).is_some() {
                stand_ins.push(index as u32 + 1);
            }
        }

        let mut child_offsets: Vec<u32> = Vec::with_capacity(node_count + 1);
        let mut cursor = 0u32;
        for &count in &child_counts {
            child_offsets.push(cursor);
            cursor += count;
        }
        child_offsets.push(cursor);
        let mut write_pos = child_offsets[..node_count].to_vec();
        let mut child_nodes: Vec<u32> = vec![0; cursor as usize];
        for (index, &parent_1based) in parents.iter().enumerate() {
            if parent_1based != 0 {
                let slot = &mut write_pos[parent_1based as usize - 1];
                child_nodes[*slot as usize] = index as u32 + 1;
                *slot += 1;
            }
        }

        let name_padded = Self::align4(name_bytes.len());
        let class_padded = Self::align4(class_bytes.len());
        let total = STUDIO_INDEX_HEADER_BYTES
            + name_padded
            + node_count * 4
            + class_padded
            + class_ends.len() * 4
            + node_count * 4
            + node_count * 4
            + (node_count + 1) * 4
            + child_nodes.len() * 4
            + stand_ins.len() * 4
            + STUDIO_INDEX_TRAILER.len();

        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(STUDIO_INDEX_MAGIC);
        out.extend_from_slice(&STUDIO_INDEX_VERSION.to_le_bytes());
        out.extend_from_slice(&(node_count as u32).to_le_bytes());
        out.extend_from_slice(&(class_ends.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&(class_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&(child_nodes.len() as u32).to_le_bytes());
        out.extend_from_slice(&(stand_ins.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        let checksum_off = out.len();
        out.extend_from_slice(&0u64.to_le_bytes());

        out.extend_from_slice(&name_bytes);
        out.resize(out.len() + (name_padded - name_bytes.len()), 0);
        for &v in &name_ends {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&class_bytes);
        out.resize(out.len() + (class_padded - class_bytes.len()), 0);
        for &v in &class_ends {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for &v in &node_classes {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for &v in &parents {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for &v in &child_offsets {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for &v in &child_nodes {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for &v in &stand_ins {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(STUDIO_INDEX_TRAILER);
        debug_assert_eq!(out.len(), total);
        let checksum = hash_payload_64(&out[STUDIO_INDEX_HEADER_BYTES..]);
        out[checksum_off..checksum_off + 8].copy_from_slice(&checksum.to_le_bytes());
        out
    }

    fn from_bytes(bytes: StudioBytes) -> Option<StudioIndex> {
        let raw = bytes.as_bytes();
        if raw.len() < STUDIO_INDEX_HEADER_BYTES + STUDIO_INDEX_TRAILER.len() || raw.len() % 4 != 0 {
            return None;
        }
        if &raw[..8] != STUDIO_INDEX_MAGIC || &raw[raw.len() - 8..] != STUDIO_INDEX_TRAILER {
            return None;
        }
        let u32_at = |off: usize| -> u32 { u32::from_le_bytes(raw[off..off + 4].try_into().unwrap()) };
        let version = u32_at(8);
        if version != STUDIO_INDEX_VERSION {
            return None;
        }
        let node_count = u32_at(12);
        let class_count = u32_at(16);
        let name_bytes_len = u32_at(20) as usize;
        let class_bytes_len = u32_at(24) as usize;
        let child_nodes_len = u32_at(28) as usize;
        let stand_in_count = u32_at(32) as usize;
        let reserved = u32_at(36);
        if reserved != 0 {
            return None;
        }
        let stored_checksum = u64::from_le_bytes(raw[40..48].try_into().unwrap());
        if stored_checksum != hash_payload_64(&raw[STUDIO_INDEX_HEADER_BYTES..]) {
            return None;
        }

        let n = node_count as usize;
        let c = class_count as usize;
        let mut off = STUDIO_INDEX_HEADER_BYTES;
        let name_bytes_off = off;
        off = off.checked_add(Self::align4(name_bytes_len))?;
        let name_ends_off = off;
        off = off.checked_add(n.checked_mul(4)?)?;
        let class_bytes_off = off;
        off = off.checked_add(Self::align4(class_bytes_len))?;
        let class_ends_off = off;
        off = off.checked_add(c.checked_mul(4)?)?;
        let node_classes_off = off;
        off = off.checked_add(n.checked_mul(4)?)?;
        let parents_off = off;
        off = off.checked_add(n.checked_mul(4)?)?;
        let child_offsets_off = off;
        off = off.checked_add(n.checked_add(1)?.checked_mul(4)?)?;
        let child_nodes_off = off;
        off = off.checked_add(child_nodes_len.checked_mul(4)?)?;
        let stand_ins_off = off;
        off = off.checked_add(stand_in_count.checked_mul(4)?)?;
        let expected_len = off.checked_add(STUDIO_INDEX_TRAILER.len())?;
        if raw.len() != expected_len {
            return None;
        }

        // Validate table invariants once on open so every lookup is bounds- and UTF-8-safe.
        let class_text = std::str::from_utf8(&raw[class_bytes_off..class_bytes_off + class_bytes_len]).ok()?;
        let class_ends = bytes.u32_slice(class_ends_off, c);
        let mut prev = 0u32;
        for &end in class_ends {
            if end < prev || (end as usize) > class_bytes_len || !class_text.is_char_boundary(end as usize) {
                return None;
            }
            prev = end;
        }

        let name_ends = bytes.u32_slice(name_ends_off, n);
        let mut prev = 0u32;
        for &end in name_ends {
            if end < prev || (end as usize) > name_bytes_len {
                return None;
            }
            prev = end;
        }

        if n > 0 {
            if c == 0 {
                return None;
            }
            for &cls in bytes.u32_slice(node_classes_off, n) {
                if cls >= class_count {
                    return None;
                }
            }
        }
        for &parent in bytes.u32_slice(parents_off, n) {
            if parent > node_count {
                return None;
            }
        }
        let child_offsets = bytes.u32_slice(child_offsets_off, n + 1);
        if child_offsets[0] != 0 || child_offsets[n] as usize != child_nodes_len {
            return None;
        }
        let mut prev = 0u32;
        for &co in child_offsets {
            if co < prev {
                return None;
            }
            prev = co;
        }
        for &child in bytes.u32_slice(child_nodes_off, child_nodes_len) {
            if child == 0 || child > node_count {
                return None;
            }
        }
        for &si in bytes.u32_slice(stand_ins_off, stand_in_count) {
            if si == 0 || si > node_count {
                return None;
            }
        }

        Some(StudioIndex {
            bytes,
            node_count,
            class_count,
            name_bytes_off,
            name_bytes_len,
            name_ends_off,
            class_bytes_off,
            class_bytes_len,
            class_ends_off,
            node_classes_off,
            parents_off,
            child_offsets_off,
            child_nodes_off,
            child_nodes_len,
            stand_ins_off,
            stand_in_count,
        })
    }

    fn from_owned(encoded: Vec<u8>) -> Option<StudioIndex> {
        if encoded.len() % 4 != 0 {
            return None;
        }
        let word_count = encoded.len() / 4;
        let mut words: Vec<u32> = Vec::with_capacity(word_count);
        unsafe {
            std::ptr::copy_nonoverlapping(encoded.as_ptr(), words.as_mut_ptr().cast::<u8>(), encoded.len());
            words.set_len(word_count);
        }
        Self::from_bytes(StudioBytes::Owned { words: words.into_boxed_slice(), byte_len: encoded.len() })
    }

    fn open_mapped(path: &Path) -> Option<StudioIndex> {
        if let Some(mapping) = plan::Mapping::open(path) {
            return Self::from_bytes(StudioBytes::Mapped(mapping));
        }
        // Fallback when mmap is unavailable (e.g., non-Windows)
        let encoded = std::fs::read(path).ok()?;
        Self::from_owned(encoded)
    }

    #[inline]
    fn node_count(&self) -> usize {
        self.node_count as usize
    }

    /// Node `node`'s name (1-based).
    #[inline]
    fn name(&self, node: u32) -> &[u8] {
        let idx = node as usize - 1;
        let ends = self.bytes.u32_slice(self.name_ends_off, self.node_count as usize);
        let end = ends[idx] as usize;
        let start = if idx > 0 { ends[idx - 1] as usize } else { 0 };
        &self.bytes.as_bytes()[self.name_bytes_off..self.name_bytes_off + self.name_bytes_len][start..end]
    }

    /// Node `node`'s class name (1-based).
    #[inline]
    fn class_name(&self, node: u32) -> &str {
        let cls = self.bytes.u32_slice(self.node_classes_off, self.node_count as usize)[node as usize - 1] as usize;
        let ends = self.bytes.u32_slice(self.class_ends_off, self.class_count as usize);
        let end = ends[cls] as usize;
        let start = if cls > 0 { ends[cls - 1] as usize } else { 0 };
        let slice = &self.bytes.as_bytes()[self.class_bytes_off..self.class_bytes_off + self.class_bytes_len][start..end];
        // SAFETY: validated UTF-8 and char boundaries in `from_bytes`.
        unsafe { std::str::from_utf8_unchecked(slice) }
    }

    /// Node `node`'s 1-based parent (`0` if root / no parent).
    #[inline]
    fn parent(&self, node: u32) -> u32 {
        self.bytes.u32_slice(self.parents_off, self.node_count as usize)[node as usize - 1]
    }

    /// Children (1-based node indices) of 1-based `node`.
    #[inline]
    fn children(&self, node: u32) -> &[u32] {
        if node == 0 || node > self.node_count {
            return &[];
        }
        let offsets = self.bytes.u32_slice(self.child_offsets_off, self.node_count as usize + 1);
        let start = offsets[node as usize - 1] as usize;
        let end = offsets[node as usize] as usize;
        &self.bytes.u32_slice(self.child_nodes_off, self.child_nodes_len)[start..end]
    }

    /// Pre-indexed 1-based node ids of stand-in ModuleScript packages.
    #[inline]
    fn stand_ins(&self) -> &[u32] {
        self.bytes.u32_slice(self.stand_ins_off, self.stand_in_count)
    }
}

/// What a script file is to Rojo (its ScriptType), which with the project's `emitLegacyScripts` gives the instance's class and
/// RunContext ([`ScriptKind::class`])
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ScriptKind {
    Server,
    Client,
    Plugin,
    Module,
}

/// The RunContext [`ScriptKind::class`] writes on a Script that needs a non-default one
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RunContextKind {
    Server,
    Client,
    Plugin,
}

impl ScriptKind {
    /// The class and the RunContext a script of this kind is made with, as `rojo build` 7.6.1 and 7.7.0 make it: with the
    /// `emitLegacyScripts` of the project file it belongs to true (the default, also when it is absent or null), a server script
    /// is a Script (Rojo writes its RunContext Legacy, the Script's default, so ree writes nothing) and a client script a
    /// LocalScript; with it false, Scripts with RunContext Server and Client. Each project file's own setting decides for its
    /// tree, a project inside another included (one without it is true whatever the outer one says); modules and plugin scripts
    /// are the same either way, and a meta file's RunContext is written after it.
    fn class(self, emit_legacy_scripts: bool) -> (KClass, Option<RunContextKind>) {
        match (self, emit_legacy_scripts) {
            (ScriptKind::Server, true) => (KClass::Script, None),
            (ScriptKind::Server, false) => (KClass::Script, Some(RunContextKind::Server)),
            (ScriptKind::Client, true) => (KClass::LocalScript, None),
            (ScriptKind::Client, false) => (KClass::Script, Some(RunContextKind::Client)),
            (ScriptKind::Plugin, _) => (KClass::Script, Some(RunContextKind::Plugin)),
            (ScriptKind::Module, _) => (KClass::ModuleScript, None),
        }
    }
}

/// Rojo's script rules: a file's suffix and the kind of script it makes (`.plugin.luau` is a Script that runs in a plugin alone).
/// A rule takes its suffix in lower case only: `A.LUAU` and `C.SERVER.LUAU` make nothing, `E.Server.luau` is a ModuleScript
/// "E.Server" (`rojo build` 7.6.1 and 7.7.0, whose sync rules are case-sensitive globs, on Windows too).
const SCRIPT_SUFFIXES: &[(&str, ScriptKind)] = &[
    (".server.luau", ScriptKind::Server),
    (".server.lua", ScriptKind::Server),
    (".client.luau", ScriptKind::Client),
    (".client.lua", ScriptKind::Client),
    (".plugin.luau", ScriptKind::Plugin),
    (".plugin.lua", ScriptKind::Plugin),
    (".luau", ScriptKind::Module),
    (".lua", ScriptKind::Module),
];

/// The files that make a directory a script, in the order Rojo looks for them (a module before a server script before a client
/// one, `.luau` before `.lua`: `rojo build` 7.6.1 and 7.7.0-rc.1 make a directory holding `init.luau` and `init.server.luau` a
/// ModuleScript); `init.csv` comes after them (a LocalizationTable: [`mount_plain_directory_as`]). Every other `init.` file is an
/// entry as any other: `init.txt` is a StringValue "init", `init.json` a JSON module "init", `init.storybook.luau` a ModuleScript
/// "init.storybook", `init.plugin.luau` a Script "init" with RunContext Plugin (7.6.1, the game's; 7.7.0 makes that one the
/// directory's script, a Script with RunContext Plugin).
const INIT_SCRIPTS: &[(&str, ScriptKind)] = &[
    ("init.luau", ScriptKind::Module),
    ("init.lua", ScriptKind::Module),
    ("init.server.luau", ScriptKind::Server),
    ("init.server.lua", ScriptKind::Server),
    ("init.client.luau", ScriptKind::Client),
    ("init.client.lua", ScriptKind::Client),
];

/// A project file's `emitLegacyScripts` (true when it is absent or null), or why Rojo refuses the project ("Failed to deserialize
/// JSON": `rojo build` 7.6.1 reads it as an optional boolean)
pub(crate) fn emits_legacy_scripts(project: &serde_json::Value) -> Result<bool, String> {
    match project.get("emitLegacyScripts") {
        None | Some(serde_json::Value::Null) => Ok(true),
        Some(serde_json::Value::Bool(emit)) => Ok(*emit),
        Some(_) => Err("emitLegacyScripts is not a boolean".into()),
    }
}

/// A project file's (`path`'s) `emitLegacyScripts` and compiled `globIgnorePaths`, or why Rojo refuses the project: its
/// `globIgnorePaths`, that setting, or a node's `$properties` or `$attributes` ([`json_model::check_tree`])
fn project_problem(project: &serde_json::Value, path: &str) -> Result<(bool, std::sync::Arc<[std::sync::Arc<ignore_paths::Glob>]>), String> {
    let globs = ignore_paths::project_globs(project)?;
    let emit = emits_legacy_scripts(project)?;
    json_model::check_tree(project.get("tree").unwrap_or(&serde_json::Value::Null), path)?;
    Ok((emit, globs.into()))
}

/// Runs `f`, which mounts the tree of a project file whose `emitLegacyScripts` is `emit`, with that setting for its scripts
fn with_legacy_scripts<T>(mount: &mut MountCounts, emit: bool, f: impl FnOnce(&mut MountCounts) -> T) -> T {
    let outer = std::mem::replace(&mut mount.emit_legacy_scripts, emit);
    let result = f(mount);
    mount.emit_legacy_scripts = outer;
    result
}

/// Whether directory entry `entry` is the file Rojo opens at `<directory>/<name>`. Rojo looks a directory's init files,
/// `init.meta.json` and `default.project.json` up by path, so the file system's case rule decides: NTFS and APFS ignore case,
/// and on Windows `rojo build` 7.6.1 makes a directory holding `Init.luau` a ModuleScript of it ([`is_init_entry`] keeps the file
/// a child too).
fn opens_as(entry: &str, name: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) { entry.eq_ignore_ascii_case(name) } else { entry == name }
}

/// Whether a directory's entry `entry` makes no child of its own: Rojo skips these names exactly as they are spelled
/// (snapshot_from_vfs), so an init file the directory found under another case (`Init.luau`, `INIT.lua`, `Init.server.luau`)
/// is also a child by its own rule ("Init", "INIT"; `INIT.LUAU` takes no rule). `.meta.json` files make nothing either
/// ([`mount_directory`]).
fn is_init_entry(entry: &str) -> bool {
    matches!(entry, "init.server.luau" | "init.server.lua" | "init.client.luau" | "init.client.lua" | "init.luau" | "init.lua" | "init.csv")
}

/// Offline stand-ins (lua/packages/*, compiled in) for packages a place keeps only in Studio.
const PACKAGE_STAND_INS: &[(&str, &str)] = &[("ui-labs", "ui-labs.luau"), ("UILabs", "ui-labs.luau")];

fn stand_in_file(name: &str) -> Option<&'static str> {
    PACKAGE_STAND_INS.iter().find(|(n, _)| *n == name).map(|(_, f)| *f)
}

/// Reflection ids cached once per mount for [`set_run_context`] so each script avoids hashing "RunContext" and its items.
#[derive(Debug, Clone, Copy)]
struct MountIds {
    run_context: Option<NameId>,
    rc_server: Option<EnumItemId>,
    rc_client: Option<EnumItemId>,
    rc_plugin: Option<EnumItemId>,
}

impl MountIds {
    fn new(reflection: &Reflection) -> Self {
        Self {
            run_context: reflection.name_id("RunContext"),
            rc_server: reflection.enum_item("RunContext", "Server"),
            rc_client: reflection.enum_item("RunContext", "Client"),
            rc_plugin: reflection.enum_item("RunContext", "Plugin"),
        }
    }

    #[inline]
    fn run_context_item(&self, kind: RunContextKind) -> Option<EnumItemId> {
        match kind {
            RunContextKind::Server => self.rc_server,
            RunContextKind::Client => self.rc_client,
            RunContextKind::Plugin => self.rc_plugin,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MountCounts {
    pub created: u32,
    pub scripts: u32,
    pub conflicts: u32,
    pub skipped: u32,
    /// The projects being mounted on the way down to the directory at hand
    project_depth: u32,
    /// The projects this mount has followed
    projects: u32,
    /// The `emitLegacyScripts` of the project file the directory at hand belongs to ([`ScriptKind::class`])
    emit_legacy_scripts: bool,
    /// Reflection ids cached lazily for [`set_run_context`]
    ids: Option<MountIds>,
}

impl MountCounts {
    #[inline]
    fn ids(&mut self, reflection: &Reflection) -> MountIds {
        *self.ids.get_or_insert_with(|| MountIds::new(reflection))
    }
}

impl Default for MountCounts {
    fn default() -> MountCounts {
        MountCounts { created: 0, scripts: 0, conflicts: 0, skipped: 0, project_depth: 0, projects: 0, emit_legacy_scripts: true, ids: None }
    }
}

fn find_child(state: &State, parent: InstanceId, name: &str) -> Option<InstanceId> {
    state.dom.find_child(parent, name.as_bytes())
}

/// The last child of `parent` named `name`
fn last_child(state: &State, parent: InstanceId, name: &str) -> Option<InstanceId> {
    state.dom.children_of(parent).iter().rev().copied().find(|&child| state.dom.at(child).name.as_bytes() == name.as_bytes())
}

/// The name a project node's instance mounts under while one of its name that its parent's `$path` made stands beside it, so that
/// it is an instance of its own ([`rename`] gives it its name after): no file or node is named so
fn beside_name(name: &str) -> String {
    format!("\u{1}{name}")
}

/// Gives `id`, a project node's instance mounted under [`beside_name`], the node's name
fn rename(engine: &Engine, id: InstanceId, name: &str) {
    let mut state = engine.state.borrow_mut();
    core::raw_set_silent(&mut state, &engine.reflection, id, K::Name as NameId, Value::String(Str::from(name)));
}

// Studio-only instances

/// The node of the Studio place's index that `id` stands for, by its name under its parent's node: the place's game is node 1,
/// a script's instance and one with no parent none. Kept on each instance worked out. Walked up to the nearest instance whose
/// node is known or settled, then back down, not recursed: a script can nest clones of a place's instances deeper than any
/// thread's stack holds frames for.
fn studio_node_of(state: &mut State, id: InstanceId) -> Option<u32> {
    let settle = |state: &mut State, id: InstanceId, node: Option<u32>| {
        let found = match node {
            Some(node) => StudioNode::Node(node),
            None => StudioNode::None,
        };
        state.dom.at_mut(id).set_studio_node(found);
    };
    // (the instances whose node comes from their parent's, the nearest to `id` first)
    let mut below: Vec<InstanceId> = Vec::new();
    let mut at = id;
    let mut node = loop {
        match state.dom.at(at).studio_node() {
            StudioNode::Node(node) => break Some(node),
            StudioNode::None => break None,
            StudioNode::Unknown => {}
        }
        let studio_game = state.project.studio.as_ref()?.game;
        let instance = state.dom.at(at);
        let found = if at == studio_game {
            Some(1)
        } else if let Some(parent) = instance.parent.filter(|_| !instance.has(flags::SCRIPT_CREATED)) {
            below.push(at);
            at = parent;
            continue;
        } else {
            None
        };
        settle(state, at, found);
        break found;
    };
    while let Some(child) = below.pop() {
        let name = state.dom.at(child).name.clone();
        let studio = &state.project.studio.as_ref()?.index;
        node = node.and_then(|node| studio.children(node).iter().copied().find(|&found| studio.name(found) == name.as_bytes()));
        settle(state, child, node);
    }
    node
}

/// Hooks.Materialize: adds the Studio-only children of `id` once (and makes a lazily imported
/// instance's children).
pub fn materialize(state: &mut State, reflection: &Reflection, id: InstanceId) {
    if state.dom.at(id).has(flags::LAZY_PENDING) {
        materialize_lazy(state, reflection, id);
    }
    if state.dom.at(id).has(flags::MATERIALIZED) {
        return;
    }
    state.dom.at_mut(id).set_flag(flags::MATERIALIZED, true);
    let Some((game, index)) = state.project.studio.as_ref().map(|s| (s.game, s.index.clone())) else { return };
    if id == game {
        return;
    }
    let Some(node) = studio_node_of(state, id) else { return };
    let children = index.children(node);
    if children.is_empty() {
        return;
    }
    // The k-th Studio child named N corresponds to the k-th existing child named N
    let mut existing: FxHashMap<Str, u32> = FxHashMap::default();
    for &child in &state.dom.at(id).children {
        *existing.entry(state.dom.at(child).name.clone()).or_default() += 1;
    }
    let mut seen: FxHashMap<Str, u32> = FxHashMap::default();
    for &child_node in children {
        let name = Str::new(index.name(child_node));
        let class_name = index.class_name(child_node);
        let count = seen.entry(name.clone()).or_default();
        *count += 1;
        if *count <= existing.get(&name).copied().unwrap_or(0) {
            continue;
        }
        // Scripts that only exist in Studio stay absent, except packages with stand-ins
        let class = reflection.class_id(class_name);
        let is_script = class.is_some_and(|c| reflection.is_k(c, KClass::LuaSourceContainer));
        let stand_in = stand_in_file(&name.to_str_lossy()).filter(|_| class_name == "ModuleScript");
        if is_script && stand_in.is_none() {
            continue;
        }
        let create_class = match class {
            Some(c) if !reflection.class(c).service => c,
            _ => reflection.k(KClass::Folder).expect("Folder"),
        };
        let placeholder = core::create(state, reflection, create_class);
        core::raw_set_silent(state, reflection, placeholder, K::Name as NameId, Value::String(name.clone()));
        let instance = state.dom.at_mut(placeholder);
        instance.set_studio_node(StudioNode::Node(child_node));
        instance.set_flag(flags::STUDIO_ONLY, true);
        if let Some(file) = stand_in {
            if let Some(source) = state.project.stand_in_sources.get(file).cloned() {
                let instance = state.dom.at_mut(placeholder);
                instance.set_source(Some(source));
                instance.set_stand_in(Some(Rc::from(file)));
            }
        }
        state.dom.attach(placeholder, id);
        state.project.studio_only_count += 1;
    }
}

/// A loopback client's place hierarchy: the server's snapshot (shared), its own DataModel at the top, and the same stand-in
/// sources (loopback/lazy.rs: each side makes the Studio-only instances of what it copied)
pub fn share_studio(server: &State, client: &mut State, client_game: InstanceId) {
    client.project.studio = server.project.studio.as_ref().map(|studio| Studio { game: client_game, index: studio.index.clone() });
    client.project.stand_in_sources = server.project.stand_in_sources.clone();
    client.project.hierarchy_path = server.project.hierarchy_path.clone();
}

/// Whether a manifest bundle waits to import at `id`: its placeholder ([`flags::BUNDLE_ROOT`]), or the instance a bundle's
/// roots or a loose bundle's members go into (model_assets.rs). A loopback join leaves it so (loopback/lazy.rs).
pub fn bundle_waits(state: &State, id: InstanceId) -> bool {
    if state.dom.at(id).has(flags::BUNDLE_ROOT) {
        return true;
    }
    #[cfg(feature = "bundles")]
    if state.project.model_assets.waits_at(id) {
        return true;
    }
    false
}

impl ProjectState {
    /// Whether the run has a place's hierarchy snapshot
    pub fn has_studio(&self) -> bool {
        self.studio.is_some()
    }
}

/// MaterializeDeep: materializes a whole subtree (Clone, GetDescendants).
pub fn materialize_deep(engine: &Engine, id: InstanceId) {
    let mut stack = vec![id];
    while let Some(node) = stack.pop() {
        crate::lua::instance::materialize(engine, node);
        engine.state.borrow().dom.at(node).children.copy_to(&mut stack);
    }
}

/// Hooks.PlaceholderUsed: a script reached a Studio-only placeholder by name (diagnostics).
pub fn placeholder_used(state: &mut State, reflection: &Reflection, id: InstanceId) {
    if !state.project.used_placeholders.insert(id) {
        return;
    }
    let class = state.dom.at(id).class;
    let full_name = state.dom.full_name(reflection, id);
    let class_name = reflection.class(class).name.to_string();
    if reflection.is_k(class, KClass::GuiBase2d) && state.project.studio_only_gui.len() < 40 {
        state.project.studio_only_gui.push(format!("{full_name} ({class_name})"));
    }
    if let Some(parent) = state.dom.at(id).parent {
        if state.project.used_placeholders.contains(&parent) {
            return;
        }
    }
    if state.project.studio_only_used.len() < 25 {
        state.project.studio_only_used.push(format!("{full_name} ({class_name})"));
    }
}

// Paths

fn normalize(path: &str) -> String {
    path.replace('\\', "/")
}

fn parent_path(path: &str) -> String {
    match path.rfind('/') {
        Some(index) => path[..index].to_string(),
        None => String::new(),
    }
}

fn batch_read_json(path: &str) -> Option<std::sync::Arc<serde_json::Value>> {
    use std::sync::{Arc, Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<FxHashMap<String, Option<Arc<serde_json::Value>>>>> = OnceLock::new();
    let map = CACHE.get_or_init(|| crate::alloc::long_lived(Default::default));
    if let Some(found) = map.lock().unwrap_or_else(|e| e.into_inner()).get(path) {
        return found.clone();
    }
    let parsed = std::fs::read(path)
        .ok()
        .and_then(|bytes| crate::alloc::long_lived(|| data_files::read_json(&bytes).ok().map(Arc::new)));
    crate::alloc::long_lived(|| {
        map.lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_string(), parsed.clone());
    });
    parsed
}

fn kept_read_json(path: &str) -> Option<std::sync::Arc<serde_json::Value>> {
    use std::sync::{Arc, OnceLock, RwLock};
    type Entry = (Option<crate::files::Stamp>, Option<Arc<serde_json::Value>>);
    static CACHE: OnceLock<RwLock<FxHashMap<String, Entry>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| crate::alloc::long_lived(Default::default));
    let file_path = Path::new(path);
    let stamp = crate::files::stamp(file_path);
    crate::files::note_stamp(file_path, stamp);
    if let Some((known_stamp, value)) = cache.read().ok().and_then(|map| map.get(path).cloned()) {
        if known_stamp == stamp {
            return value;
        }
    }
    let Some(stamp_before) = stamp else {
        if let Ok(mut map) = cache.write() {
            crate::alloc::long_lived(|| map.insert(path.to_string(), (None, None)));
        }
        return None;
    };
    let parsed = std::fs::read(path)
        .ok()
        .and_then(|bytes| crate::alloc::long_lived(|| data_files::read_json(&bytes).ok().map(Arc::new)));
    if let Some(value) = parsed {
        // Only cache a successful parse whose file stamp did not change while reading.
        if crate::files::stamp(file_path) == Some(stamp_before) {
            if let Ok(mut map) = cache.write() {
                crate::alloc::long_lived(|| map.insert(path.to_string(), (Some(stamp_before), Some(value.clone()))));
            }
        }
        return Some(value);
    }
    // Never cache a failed read or parse of an existing file (e.g., a file observed mid-write).
    if let Ok(mut map) = cache.write() {
        map.remove(path);
    }
    None
}

/// A JSON file of the project's (a project file, ree's own settings), read as Rojo reads its JSON files (lenient JSONC,
/// data_files.rs; strict JSON reads as serde_json reads it); None when it does not read
fn read_json(path: &str) -> Option<std::sync::Arc<serde_json::Value>> {
    if let Some(files) = template_files() {
        return files.json(path);
    }
    read_json_now(path)
}

/// [`read_json`], of the file as it is now
fn read_json_now(path: &str) -> Option<std::sync::Arc<serde_json::Value>> {
    if crate::lua::modules::is_batch_frozen() {
        crate::files::note(Path::new(path));
        return batch_read_json(path);
    }
    if crate::lua::modules::keeping_between_runs() {
        return kept_read_json(path);
    }
    crate::files::note(Path::new(path));
    data_files::read_json(&std::fs::read(path).ok()?).ok().map(std::sync::Arc::new)
}

/// A project's places, at its folder: `{"environments": [{"name": "<Place>", "projectFile":
/// "<root>/default.project.json", "studioPlaceId": <id>}]}`. A root that is the folder of a place's
/// project file belongs to that place ([`find_hierarchy_snapshot`], [`declared_place_id`]).
pub const PLACES_FILE: &str = "studio-places.json";
/// Where a project keeps each place's Studio hierarchy snapshot, `<dir>/<Place>.json` (`{"nodes":
/// [{"name", "className", "parent"}]}`, a node's parent an index into the list, -1 for the DataModel)
pub const SNAPSHOTS_DIR: &str = "studio-snapshots";
/// A project's data roots: `{"<key>": ["<path>", ...]}` at its folder lists the folders that each
/// `<project>/external/<Name>/src` checkout holds for the game ([`data_roots`]); a path may start with
/// the prefix, which is dropped.
pub const DATA_ROOTS_FILE: &str = "data-roots.json";
pub const DATA_ROOTS_KEY: &str = "paths";
const DATA_ROOTS_PREFIX: &str = "";
/// The Studio names of mounted files whose names a file system cannot hold, at a project's folder
/// ([`apply_studio_names`])
pub const STUDIO_NAME_MAP: &str = "studio-name-map.json";

/// A place's Studio hierarchy snapshot (`<project>/<SNAPSHOTS_DIR>/<Place>.json`), parsed once
/// per process and file modification time.
#[derive(serde::Deserialize)]
pub struct HierarchySnapshot {
    pub nodes: Vec<HierarchyNode>,
}

#[derive(serde::Deserialize)]
pub struct HierarchyNode {
    #[serde(default)]
    pub name: String,
    #[serde(default, rename = "className")]
    pub class_name: String,
    #[serde(default)]
    pub parent: Option<i64>,
}

pub fn load_hierarchy(path: &str) -> Option<std::sync::Arc<HierarchySnapshot>> {
    use std::sync::{Arc, Mutex, OnceLock};
    type Entry = (String, Option<std::time::SystemTime>, Arc<HierarchySnapshot>);
    static CACHE: OnceLock<Mutex<Vec<Entry>>> = OnceLock::new();
    crate::files::note(Path::new(path));
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let cache = CACHE.get_or_init(Default::default);
    if let Ok(entries) = cache.lock() {
        if let Some((_, _, found)) = entries.iter().find(|(p, m, _)| p == path && *m == modified) {
            return Some(found.clone());
        }
    }
    let bytes = std::fs::read(path).ok()?;
    // (kept for the process: parsed into the long-lived heap)
    let snapshot: HierarchySnapshot = crate::alloc::long_lived(|| serde_json::from_slice(&bytes)).ok()?;
    let snapshot = crate::alloc::long_lived(|| Arc::new(snapshot));
    if let Ok(mut entries) = cache.lock() {
        entries.retain(|(p, _, _)| p != path);
        crate::alloc::long_lived(|| entries.push((path.to_string(), modified, snapshot.clone())));
    }
    Some(snapshot)
}

/// Fast streaming 128-bit content hash over 8-byte words (used for content-addressed StudioIndex files).
/// Partial trailing bytes are buffered across `update` calls so arbitrary read boundaries hash identically
/// to a single-shot buffer.
#[derive(Clone, Copy)]
struct Hash128 {
    a: u64,
    b: u64,
    len: u64,
    tail: [u8; 8],
    tail_len: u8,
}

impl Hash128 {
    fn new() -> Self {
        let mut h = Hash128 {
            a: 0x9e37_79b9_7f4a_7c15,
            b: 0xc2b2_ae3d_27d4_eb4f,
            len: 0,
            tail: [0u8; 8],
            tail_len: 0,
        };
        // Bind the stand-in package list into the content key so changing it invalidates old files.
        for &(name, file) in PACKAGE_STAND_INS {
            h.update(name.as_bytes());
            h.update(&[0]);
            h.update(file.as_bytes());
            h.update(&[0xff]);
        }
        h.flush_tail();
        h.len = 0;
        h
    }

    fn new_raw() -> Self {
        Hash128 {
            a: 0x517c_c1b7_2722_0a95,
            b: 0x94d0_49bb_1331_11eb,
            len: 0,
            tail: [0u8; 8],
            tail_len: 0,
        }
    }

    #[inline]
    fn mix_word(&mut self, word: u64) {
        self.a = (self.a ^ word).wrapping_mul(0x9e37_79b1_85eb_ca87).rotate_left(27);
        self.b = (self.b.wrapping_add(word)).wrapping_mul(0xc2b2_ae3d_27d4_eb4f).rotate_left(31);
    }

    fn flush_tail(&mut self) {
        let n = self.tail_len as usize;
        if n > 0 {
            for slot in &mut self.tail[n..] {
                *slot = 0;
            }
            let word = u64::from_le_bytes(self.tail);
            self.a = (self.a ^ word).wrapping_mul(0x9e37_79b1_85eb_ca87).rotate_left(27);
            self.b = (self.b.wrapping_add(word ^ (n as u64))).wrapping_mul(0xc2b2_ae3d_27d4_eb4f).rotate_left(31);
            self.tail = [0u8; 8];
            self.tail_len = 0;
        }
    }

    fn update(&mut self, mut bytes: &[u8]) {
        self.len = self.len.wrapping_add(bytes.len() as u64);
        if self.tail_len > 0 {
            let need = 8 - self.tail_len as usize;
            let take = need.min(bytes.len());
            self.tail[self.tail_len as usize..self.tail_len as usize + take].copy_from_slice(&bytes[..take]);
            self.tail_len += take as u8;
            bytes = &bytes[take..];
            if self.tail_len == 8 {
                let word = u64::from_le_bytes(self.tail);
                self.tail = [0u8; 8];
                self.tail_len = 0;
                self.mix_word(word);
            }
        }
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self.mix_word(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.tail[..rem.len()].copy_from_slice(rem);
            self.tail_len = rem.len() as u8;
        }
    }

    fn finish(mut self) -> (u64, u64) {
        self.flush_tail();
        let mut a = self.a ^ self.len;
        let mut b = self.b.wrapping_add(self.len.rotate_left(17));
        a ^= a >> 33;
        a = a.wrapping_mul(0xff51_afd7_ed55_8ccd);
        a ^= a >> 33;
        a = a.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        a ^= a >> 33;
        b ^= b >> 30;
        b = b.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        b ^= b >> 27;
        b = b.wrapping_mul(0x94d0_49bb_1331_11eb);
        b ^= b >> 31;
        (a ^ b.rotate_left(13), b ^ a.rotate_right(19))
    }
}

pub(crate) fn hash_payload_64(bytes: &[u8]) -> u64 {
    let mut h = Hash128::new_raw();
    h.update(bytes);
    let (a, b) = h.finish();
    a ^ b.rotate_left(7)
}

fn hash_bytes_128(bytes: &[u8]) -> (u64, u64) {
    let mut h = Hash128::new();
    h.update(bytes);
    h.finish()
}

fn hash_file_128(path: &Path) -> Option<(u64, u64)> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut h = Hash128::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(h.finish())
}

/// Whether `stamp`'s mtime is recent enough relative to `now` that a same-length rewrite could share the same tick.
fn stamp_is_recent_at(stamp: crate::files::Stamp, now: std::time::SystemTime) -> bool {
    let Ok(since_epoch) = now.duration_since(std::time::UNIX_EPOCH) else {
        return true;
    };
    #[cfg(windows)]
    let (now, window) = ((since_epoch.as_nanos() / 100) as u64 + 116_444_736_000_000_000, 20_000_000u64);
    #[cfg(not(windows))]
    let (now, window) = (since_epoch.as_nanos() as u64, 2_000_000_000u64);
    stamp.modified.abs_diff(now) < window
}

/// Per-user cache root (`%LOCALAPPDATA%/ree`, `~/Library/Caches/ree`, `$XDG_CACHE_HOME/ree`, or
/// `~/.cache/ree`), matching `lib.rs::per_user_cache_dir`. Returns `None` if unavailable.
pub(crate) fn per_user_ree_cache_dir() -> Option<PathBuf> {
    let env_path = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let cache = match std::env::consts::OS {
        "windows" => env_path("LOCALAPPDATA"),
        "macos" => env_path("HOME").map(|home| home.join("Library/Caches")),
        _ => env_path("XDG_CACHE_HOME").filter(|dir| dir.is_absolute()).or_else(|| env_path("HOME").map(|home| home.join(".cache"))),
    };
    cache.filter(|dir| dir.is_absolute()).map(|dir| dir.join("ree"))
}

/// Read directories (searched in order, read-only) and optional write directory for an immutable
/// content-addressed store (`kind`, e.g. `"studio"` or `"reflection"`).
///
/// - Without `RUR_STATE_DIR` / `RUR_CACHE_DIR`: reads and writes share `<per_user_cache>/ree/shared/<kind>`
///   across every checkout, worktree, host, and standalone binary on the machine.
/// - With `RUR_STATE_DIR` / `RUR_CACHE_DIR`: reads check `<state_dir>/<kind>` first and then probe
///   `<per_user_cache>/ree/shared/<kind>` read-only (never creating dirs or writing outside the override);
///   writes go strictly to `<state_dir>/<kind>`.
/// - Setting `REE_SHARED_CACHE=0` disables the per-user shared directory.
pub(crate) fn shared_store_dirs(repo: &Path, kind: &str) -> (Vec<PathBuf>, Option<PathBuf>) {
    let has_override = std::env::var_os("RUR_STATE_DIR").is_some_and(|v| !v.is_empty())
        || std::env::var_os("RUR_CACHE_DIR").is_some_and(|v| !v.is_empty());
    let allow_shared = std::env::var_os("REE_SHARED_CACHE").as_deref() != Some(std::ffi::OsStr::new("0"));
    let shared = allow_shared.then(|| per_user_ree_cache_dir().map(|d| d.join("shared").join(kind))).flatten();

    if has_override {
        let own = crate::try_state_dir(repo).ok().map(|d| d.join(kind));
        let mut reads = Vec::new();
        if let Some(dir) = &own {
            reads.push(dir.clone());
        }
        if let Some(dir) = shared {
            if !reads.iter().any(|existing| existing == &dir) {
                reads.push(dir);
            }
        }
        return (reads, own);
    }

    if let Some(dir) = shared {
        return (vec![dir.clone()], Some(dir));
    }
    if repo.as_os_str().is_empty() && !crate::is_standalone_binary() {
        return (Vec::new(), None);
    }
    match crate::try_state_dir(repo).ok().map(|d| d.join(kind)) {
        Some(dir) => (vec![dir.clone()], Some(dir)),
        None => (Vec::new(), None),
    }
}

/// Removes stale `.tmp` files (>5 min old) and keeps at most `max_files` newest files with `ext`
/// inside `dir`. Removal errors (e.g. a file mapped by another process) are ignored.
pub(crate) fn sweep_immutable_store_dir(dir: &Path, ext: &str, max_files: usize) {
    let Ok(read_dir) = std::fs::read_dir(dir) else { return };
    let now = std::time::SystemTime::now();
    let stale_tmp = std::time::Duration::from_secs(300);
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let modified = entry.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        if name.ends_with(".tmp") {
            if now.duration_since(modified).unwrap_or_default() > stale_tmp {
                let _ = std::fs::remove_file(&path);
            }
        } else if name.ends_with(ext) {
            entries.push((modified, path));
        }
    }
    if entries.len() <= max_files {
        return;
    }
    crate::sort::by(&mut entries, |a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, old_path) in entries.into_iter().skip(max_files) {
        let _ = std::fs::remove_file(old_path);
    }
}

fn studio_cache_file(dir: &Path, hash: (u64, u64)) -> PathBuf {
    dir.join(format!("v{STUDIO_INDEX_VERSION}-{:016x}{:016x}.studio", hash.0, hash.1))
}

/// Loads `path`'s binary [`StudioIndex`], reusing an in-process entry when unchanged, else mapping
/// an immutable content-addressed `.studio` file from `read_dirs` (building and atomically renaming
/// into `write_dir` on miss, corrupt file, or older version). Never retains [`HierarchySnapshot`]
/// in memory, and never caches a recent mtime stamp that could hide a same-tick edit after the
/// recency window closes.
fn load_studio_index_in(path: &str, read_dirs: &[PathBuf], write_dir: Option<&Path>) -> Option<std::sync::Arc<StudioIndex>> {
    load_studio_index_in_at(path, read_dirs, write_dir, std::time::SystemTime::now)
}

fn load_studio_index_in_at(
    path: &str,
    read_dirs: &[PathBuf],
    write_dir: Option<&Path>,
    mut now: impl FnMut() -> std::time::SystemTime,
) -> Option<std::sync::Arc<StudioIndex>> {
    use std::sync::{Arc, Mutex, OnceLock};
    type Entry = (String, Option<crate::files::Stamp>, (u64, u64), Arc<StudioIndex>);
    static CACHE: OnceLock<Mutex<Vec<Entry>>> = OnceLock::new();

    let source_path = Path::new(path);
    crate::files::note(source_path);
    let stamp = crate::files::stamp(source_path);
    let stable_stamp = stamp.filter(|st| !stamp_is_recent_at(*st, now()));
    let cache = CACHE.get_or_init(Default::default);
    if let Some(st) = stable_stamp {
        if let Ok(entries) = cache.lock() {
            if let Some((_, _, _, found)) = entries.iter().find(|(p, s, _, _)| p == path && *s == Some(st)) {
                return Some(found.clone());
            }
        }
    }

    let hash = hash_file_128(source_path)?;
    if let Ok(mut entries) = cache.lock() {
        if let Some((_, cached_stamp, _, found)) = entries.iter_mut().find(|(p, _, h, _)| p == path && *h == hash) {
            if cached_stamp.is_none() && stable_stamp.is_some() {
                *cached_stamp = stable_stamp;
            }
            return Some(found.clone());
        }
    }

    for dir in read_dirs {
        let target = studio_cache_file(dir, hash);
        if let Some(index) = StudioIndex::open_mapped(&target) {
            let index = crate::alloc::long_lived(|| Arc::new(index));
            if let Ok(mut entries) = cache.lock() {
                entries.retain(|(p, _, _, _)| p != path);
                crate::alloc::long_lived(|| entries.push((path.to_string(), stable_stamp, hash, index.clone())));
            }
            return Some(index);
        }
    }

    // Cold build (or cache miss / invalid file on disk): parse JSON, encode binary, drop JSON immediately.
    let pre_stamp = crate::files::stamp(source_path);
    let raw_bytes = std::fs::read(source_path).ok()?;
    let actual_hash = hash_bytes_128(&raw_bytes);
    let snapshot: HierarchySnapshot = serde_json::from_slice(&raw_bytes).ok()?;
    let encoded = StudioIndex::encode(&snapshot);
    drop(snapshot);
    drop(raw_bytes);

    let index = if let Some(dir) = write_dir {
        let target = studio_cache_file(dir, actual_hash);
        let _ = std::fs::create_dir_all(dir);
        let _ = crate::files::write_atomic(&target, &encoded);
        sweep_immutable_store_dir(dir, ".studio", STUDIO_INDEX_MAX_FILES);
        StudioIndex::open_mapped(&target).or_else(|| StudioIndex::from_owned(encoded))?
    } else {
        StudioIndex::from_owned(encoded)?
    };
    let index = crate::alloc::long_lived(|| Arc::new(index));
    let actual_stable_stamp = crate::files::stamp(source_path).filter(|st| Some(*st) == pre_stamp && !stamp_is_recent_at(*st, now()));
    if let Ok(mut entries) = cache.lock() {
        entries.retain(|(p, _, _, _)| p != path);
        crate::alloc::long_lived(|| entries.push((path.to_string(), actual_stable_stamp, actual_hash, index.clone())));
    }
    Some(index)
}

fn load_studio_index(engine: &Engine, path: &str) -> Option<std::sync::Arc<StudioIndex>> {
    let (read_dirs, write_dir) = shared_store_dirs(&engine.options.repo, "studio");
    load_studio_index_in(path, &read_dirs, write_dir.as_deref())
}

/// The Studio hierarchy snapshot of the place the roots belong to (`<project>/<PLACES_FILE>`).
pub fn find_hierarchy_snapshot(roots: &[String]) -> Option<String> {
    for root in roots {
        let normalized = normalize(root);
        let project_root = parent_path(&normalized);
        if project_root.is_empty() {
            continue;
        }
        let Some(config) = read_json(&format!("{project_root}/{PLACES_FILE}")) else { continue };
        let Some(environments) = config.get("environments").and_then(|e| e.as_array()) else { continue };
        for environment in environments {
            let project_file = environment.get("projectFile").and_then(|p| p.as_str()).map(normalize).unwrap_or_default();
            let Some(name) = environment.get("name").and_then(|n| n.as_str()) else { continue };
            if format!("{project_root}/{}", parent_path(&project_file)) != normalized {
                continue;
            }
            let committed = format!("{project_root}/{SNAPSHOTS_DIR}/{name}.json");
            crate::files::note(Path::new(&committed));
            if Path::new(&committed).is_file() {
                return Some(committed);
            }
        }
    }
    None
}

/// The place id a project declares for these roots ([`PLACES_FILE`] `studioPlaceId`).
pub fn declared_place_id(roots: &[String]) -> Option<f64> {
    for root in roots {
        let normalized = normalize(root);
        let project_root = parent_path(&normalized);
        if project_root.is_empty() {
            continue;
        }
        let Some(config) = read_json(&format!("{project_root}/{PLACES_FILE}")) else { continue };
        let Some(environments) = config.get("environments").and_then(|e| e.as_array()) else { continue };
        for environment in environments {
            let project_file = environment.get("projectFile").and_then(|p| p.as_str()).map(normalize).unwrap_or_default();
            if format!("{project_root}/{}", parent_path(&project_file)) == normalized {
                if let Some(id) = environment.get("studioPlaceId").and_then(|v| v.as_f64()) {
                    return Some(id);
                }
            }
        }
    }
    None
}

/// rur.json at the project root: the first root folder with a value for `key` wins.
pub fn project_setting(roots: &[String], key: &str) -> Option<serde_json::Value> {
    for root in roots {
        let normalized = normalize(root);
        let trimmed = normalized.trim_end_matches('/');
        let (project_root, folder) = trimmed.rsplit_once('/')?;
        let Some(config) = read_json(&format!("{project_root}/rur.json")) else { continue };
        if let Some(value) = config.get(key).and_then(|values| values.get(folder)) {
            if !value.is_null() {
                return Some(value.clone());
            }
        }
    }
    None
}

// Filesystem scan (same listing order and directory checks as the Luau scan)

#[derive(Clone)]
struct ScanNode {
    path: String,
    /// In Rojo's order ([`sort_listing`]); shared with what a mount keeps of it ([`RootListings`])
    entries: std::sync::Arc<[String]>,
    /// The entries' stamps from the listing, when a process keeps compiled modules (they check
    /// a module file is unchanged without a query per file)
    stamps: Vec<Option<crate::files::Stamp>>,
    dirs: FxHashMap<String, ScanNode>,
    /// Entries that are links back to a directory on the way down to them (the entry, that directory's
    /// path): not listed, since the directory would hold itself without end
    loops: Vec<(String, String)>,
    /// A file or directory below was listed through a link, whose target a watch on this tree does not see
    linked: bool,
    /// A [`GIT_DIRECTORY`] below a listed one, left unlisted: it mounts as an empty Folder
    unlisted: bool,
    /// Approximate instance count in this subtree (used to pre-reserve the DOM slot arena).
    approx_instances: usize,
    /// Whether an entry is named as a meta file (`*.meta.json`, in any case): only then does a file entry look for the meta
    /// file beside it ([`adjacent_meta_file`])
    meta_files: bool,
    /// Whether any entry starts with `init.` (ignoring ASCII case), so plain directory mounts skip scanning for init files
    has_init: bool,
    /// Index of the first `default.project.json` entry (matching [`opens_as`]), if present
    default_project: Option<u32>,
}

/// Scans `entries` once for meta files, `init.*` entries, and `default.project.json`.
fn scan_entry_flags(entries: &[String]) -> (bool, bool, Option<u32>) {
    let mut meta_files = false;
    let mut has_init = false;
    let mut default_project = None;
    for (index, entry) in entries.iter().enumerate() {
        if !meta_files && ends_with_ignore_ascii_case(entry, ".meta.json") {
            meta_files = true;
        }
        if !has_init && starts_with_ignore_ascii_case(entry, "init.") {
            has_init = true;
        }
        if default_project.is_none() && opens_as(entry, "default.project.json") {
            default_project = Some(index as u32);
        }
        if meta_files && has_init && default_project.is_some() {
            break;
        }
    }
    (meta_files, has_init, default_project)
}

/// A directory's entries (with their kinds and, when kept, their stamps) in the order Rojo mounts them: memofs sorts a
/// listing by file name, which compares code points (UTF-8 bytes; a name's case first: `Bar.server.luau` before `bar.luau`,
/// U+FF61 before U+1F600), so a directory's children come in the order of the names of the entries that made them, not of
/// their instance names (`a-b.luau`, `a.b.luau`, `a.luau`, `a.server.luau`, `a_b.luau`; `zz.project.json` named "AAA" among
/// the z's). `rojo build` 7.6.1 and 7.7.0 on Windows; NTFS lists names by their UTF-16 code units with case folded.
fn sort_listing(entries: &mut Vec<String>, kinds: &mut Vec<Option<crate::files::EntryKind>>, stamps: &mut Vec<Option<crate::files::Stamp>>) {
    if entries.is_sorted() {
        return;
    }
    let mut order: Vec<u32> = (0..entries.len() as u32).collect();
    order.sort_unstable_by(|&a, &b| entries[a as usize].cmp(&entries[b as usize]));
    let mut names: Vec<Option<String>> = std::mem::take(entries).into_iter().map(Some).collect();
    *entries = order.iter().map(|&index| names[index as usize].take().unwrap_or_default()).collect();
    *kinds = order.iter().map(|&index| kinds[index as usize]).collect();
    if !stamps.is_empty() {
        *stamps = order.iter().map(|&index| stamps[index as usize]).collect();
    }
}

/// The directory Git keeps a repository's own data in. Rojo builds it as any folder (`rojo build` 7.6.1 and 7.7.0-rc.1: a
/// Folder for each directory in it, and an instance for each file a sync rule takes, such as the JSON files tools leave
/// there), which is thousands of Folders for a repository with worktrees and remote branches. A scan lists none of it: a
/// `.git` below a mounted directory mounts as an empty Folder, reported ([`mount_plain_directory_as`]). A `.git` file (a
/// submodule's or a worktree's link to its repository) is a file no sync rule takes, in Rojo or here.
const GIT_DIRECTORY: &str = ".git";

/// A directory on the way a walk took to the one it lists, for finding a link back to one of them.
struct Above<'a> {
    path: &'a str,
    /// Its real path, the links resolved: found once, when a link below asks
    real: std::sync::OnceLock<Option<std::path::PathBuf>>,
    up: Option<&'a Above<'a>>,
}

impl<'a> Above<'a> {
    fn new(path: &'a str, up: Option<&'a Above<'a>>) -> Self {
        Above { path, real: std::sync::OnceLock::new(), up }
    }

    /// The path of the directory on this way that link `child` leads back to, if it does.
    fn looped_by(&self, child: &Path) -> Option<&'a str> {
        let target = std::fs::canonicalize(child).ok()?;
        let mut at = Some(self);
        while let Some(above) = at {
            if above.real.get_or_init(|| std::fs::canonicalize(above.path).ok()).as_deref() == Some(target.as_path()) {
                return Some(above.path);
            }
            at = above.up;
        }
        None
    }
}

/// Whether a scan checks entry `entry` for a directory: any but a Luau source's name. A name that starts with a dot is listed
/// and mounted as any other, as Rojo builds it (a package manager's folder, pesde's `Packages/.pesde`, which its link
/// modules require through), but for [`GIT_DIRECTORY`]'s contents.
fn may_be_directory(entry: &str) -> bool {
    !ends_with_ignore_ascii_case(entry, ".luau") && !ends_with_ignore_ascii_case(entry, ".lua")
}

/// Lists a directory tree (directories checked and scanned in parallel; listing order kept).
fn scan(path: String) -> ScanNode {
    scan_below(path, None)
}

/// [`scan`] of a directory the walk reached through the directories `up`.
fn scan_below(path: String, up: Option<&Above>) -> ScanNode {
    use rayon::prelude::*;
    let mut entries = Vec::new();
    let mut kinds = Vec::new();
    let mut stamps = Vec::new();
    let stamped = crate::lua::modules::keeping_between_runs() && !crate::lua::modules::is_batch_frozen();
    // (Windows: the directory's own listing, read in large blocks, holds every entry's name, kind, length and times:
    // files::list_directory, with no query per entry and no 8.3 names looked up. Where a directory cannot be listed
    // so, and on other systems, std lists it.)
    #[cfg(windows)]
    let listed = crate::files::list_directory(Path::new(&path));
    #[cfg(not(windows))]
    let listed: Option<Vec<crate::files::Listed>> = None;
    if let Some(mut listed) = listed {
        if !listed.is_sorted_by(|a, b| a.name <= b.name) {
            listed.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        }
        entries.reserve(listed.len());
        kinds.reserve(listed.len());
        if stamped {
            stamps.reserve(listed.len());
        }
        for entry in listed {
            kinds.push(Some(entry.kind));
            if stamped {
                stamps.push(entry.plain);
            }
            entries.push(entry.name);
        }
    } else if let Ok(read) = std::fs::read_dir(&path) {
        let mut valid = true;
        for entry in read {
            let Ok(entry) = entry else {
                valid = false;
                break;
            };
            match entry.file_name().into_string() {
                Ok(name) => {
                    kinds.push(entry.file_type().ok().map(crate::files::EntryKind::of));
                    if stamped {
                        stamps.push(crate::files::entry_stamp(&entry));
                    }
                    entries.push(name);
                }
                Err(_) => {
                    valid = false;
                    break;
                }
            }
        }
        if !valid {
            entries.clear();
            kinds.clear();
            stamps.clear();
        }
    }
    sort_listing(&mut entries, &mut kinds, &mut stamps);
    let mut has_symlink = false;
    // Pre-filter candidate subdirectories without rayon overhead on leaf directories (the common case).
    let mut candidates: Vec<usize> = Vec::new();
    for (index, (entry, kind)) in entries.iter().zip(kinds.iter()).enumerate() {
        if !kind.is_some_and(|k| !k.is_symlink()) {
            has_symlink = true;
        }
        if !may_be_directory(entry) {
            continue;
        }
        let plain = kind.is_some_and(|k| !k.is_symlink()) && !entry.ends_with(['.', ' ']);
        if plain && !kind.unwrap().is_dir() {
            continue;
        }
        candidates.push(index);
    }
    if candidates.is_empty() {
        let approx_instances = entries.len();
        let (meta_files, has_init, default_project) = scan_entry_flags(&entries);
        return ScanNode { path, entries: entries.into(), stamps, dirs: FxHashMap::default(), loops: Vec::new(), linked: has_symlink, unlisted: false, approx_instances, meta_files, has_init, default_project };
    }
    let here = Above::new(&path, up);
    let visit = |index: usize| -> Option<(String, Result<ScanNode, String>)> {
        let entry = &entries[index];
        let kind = kinds[index];
        let child = format!("{path}/{entry}");
        // Lune's isDir on the joined path (follows links; Windows drops a trailing dot, so a
        // directory named "X." is not a directory to the Luau scan either). The listing's own
        // type says the same for any other entry, without a query per entry.
        let plain = kind.is_some_and(|kind| !kind.is_symlink()) && !entry.ends_with(['.', ' ']);
        let is_dir = match kind {
            Some(kind) if plain => kind.is_dir(),
            _ => std::fs::metadata(&child).is_ok_and(|m| m.is_dir()),
        };
        if !is_dir {
            return None;
        }
        if entry == GIT_DIRECTORY {
            return Some((entry.clone(), Ok(ScanNode { path: child, entries: Vec::new().into(), stamps: Vec::new(), dirs: FxHashMap::default(), loops: Vec::new(), linked: false, unlisted: true, approx_instances: 1, meta_files: false, has_init: false, default_project: None })));
        }
        let via_link = !kind.is_some_and(|kind| !kind.is_symlink());
        if let Some(above) = via_link.then(|| here.looped_by(Path::new(&child))).flatten() {
            return Some((entry.clone(), Err(above.to_string())));
        }
        let mut node = scan_below(child, Some(&here));
        node.linked |= via_link;
        Some((entry.clone(), Ok(node)))
    };
    let found: Vec<(String, Result<ScanNode, String>)> = if candidates.len() == 1 {
        visit(candidates[0]).into_iter().collect()
    } else {
        candidates.into_par_iter().filter_map(visit).collect()
    };
    let mut dirs = FxHashMap::default();
    let mut loops = Vec::new();
    for (entry, found) in found {
        match found {
            Ok(node) => {
                dirs.insert(entry, node);
            }
            Err(above) => loops.push((entry, above)),
        }
    }
    let linked = has_symlink || dirs.values().any(|dir| dir.linked);
    let approx_instances = entries.len() + dirs.values().map(|d| d.approx_instances).sum::<usize>();
    let (meta_files, has_init, default_project) = scan_entry_flags(&entries);
    ScanNode { path, entries: entries.into(), stamps, dirs, loops, linked, unlisted: false, approx_instances, meta_files, has_init, default_project }
}

#[test]
fn a_scan_lists_dot_directories_but_not_what_a_git_directory_below_holds() {
    let root = std::env::temp_dir().join(format!("ree-dot-scan-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for file in [".hidden/value.luau", ".git/x.luau", ".git/objects/ab/cdef"] {
        std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        std::fs::write(root.join(file), "return 1").unwrap();
    }
    let path = root.to_string_lossy().replace('\\', "/");
    let node = scan(path.clone());
    assert_eq!(node.dirs.get(".hidden").map(|dir| dir.entries.to_vec()), Some(vec!["value.luau".to_string()]));
    assert_eq!(node.dirs.get(".git").map(|git| (git.entries.len(), git.dirs.len())), Some((0, 0)), "nothing below a .git is listed");
    // (a .git mounted itself is listed: its mount names it)
    assert!(scan(format!("{path}/.git")).dirs.contains_key("objects"));
    std::fs::remove_dir_all(&root).unwrap();
}

/// One scan per key for a whole batch (`ree run --batch` keeps the filesystem frozen): the first thread that asks for a
/// key makes its value, the threads that ask meanwhile wait for it, and every later one is answered with what was kept.
struct ScanFlights<V> {
    slots: std::sync::Mutex<FxHashMap<String, ScanSlot<V>>>,
}

/// A key's flight: where it stands, and what its waiters wait on
type ScanSlot<V> = std::sync::Arc<(std::sync::Mutex<ScanFlight<V>>, std::sync::Condvar)>;

enum ScanFlight<V> {
    /// Its owner is scanning
    Running,
    /// Scanned: the value kept for the batch
    Done(V),
    /// Its owner unwound before it had a value (a panic in the scan): the key is free again
    Abandoned,
}

/// A flight's owner. When it goes without having kept a value, unwinding from a panic in its scan, the flight is marked
/// abandoned, its waiters are woken and the key is taken out of the map: a waiter then scans for itself, and so does
/// every later run. Without it the waiters stayed on the condition variable for ever, and every later mount of the key
/// behind them.
struct ScanOwner<'a, V> {
    flights: &'a ScanFlights<V>,
    key: &'a str,
    slot: ScanSlot<V>,
}

impl<V> Drop for ScanOwner<'_, V> {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.slot;
        {
            let mut flight = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(*flight, ScanFlight::Running) {
                return;
            }
            *flight = ScanFlight::Abandoned;
        }
        cvar.notify_all();
        // (only this flight's own entry: a later owner of the key has another slot)
        let mut slots = self.flights.slots.lock().unwrap_or_else(|e| e.into_inner());
        if slots.get(self.key).is_some_and(|current| std::sync::Arc::ptr_eq(current, &self.slot)) {
            slots.remove(self.key);
        }
    }
}

impl<V: Clone> ScanFlights<V> {
    fn new() -> Self {
        ScanFlights { slots: std::sync::Mutex::new(FxHashMap::default()) }
    }

    /// The value of `key`: made now by `make` when no thread made it yet (`keep` gives the copy kept for the batch, in
    /// the heap that outlives the run: crate::alloc), else the kept one, waited for while its owner scans.
    fn run(&self, key: &str, make: impl Fn() -> V, keep: impl Fn(&V) -> V) -> V {
        use std::sync::{Arc, Condvar, Mutex};
        loop {
            let (slot, owner) = {
                let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
                match slots.get(key) {
                    Some(existing) => (existing.clone(), false),
                    None => {
                        let created: ScanSlot<V> = crate::alloc::long_lived(|| Arc::new((Mutex::new(ScanFlight::Running), Condvar::new())));
                        crate::alloc::long_lived(|| slots.insert(key.to_string(), created.clone()));
                        (created, true)
                    }
                }
            };
            if owner {
                // (dropped at the end of this block, or by a panic in `make`: then the waiters wake and the key is free)
                let owner = ScanOwner { flights: self, key, slot };
                let made = make();
                let kept = keep(&made);
                let (lock, cvar) = &*owner.slot;
                *lock.lock().unwrap_or_else(|e| e.into_inner()) = ScanFlight::Done(kept);
                cvar.notify_all();
                return made;
            }
            let (lock, cvar) = &*slot;
            let mut flight = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                match &*flight {
                    ScanFlight::Done(value) => return value.clone(),
                    // (its owner unwound: this thread asks again, and scans itself when no other took the key)
                    ScanFlight::Abandoned => break,
                    ScanFlight::Running => flight = cvar.wait(flight).unwrap_or_else(|e| e.into_inner()),
                }
            }
        }
    }
}

/// A flight whose owner panics in its scan wakes its waiters, which scan for themselves, and leaves the key free for
/// the runs after it.
#[test]
fn a_scan_flight_whose_owner_panics_wakes_its_waiters_and_frees_the_key() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let flights: std::sync::Arc<ScanFlights<u32>> = std::sync::Arc::new(ScanFlights::new());
    let (started, wait_started) = std::sync::mpsc::channel();
    let owner = {
        let flights = flights.clone();
        std::thread::spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                flights.run(
                    "root",
                    || {
                        started.send(()).unwrap();
                        // (until the waiters wait on this flight's slot: its map entry, this owner and the two of them)
                        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                        while flights.slots.lock().unwrap().get("root").is_some_and(|slot| std::sync::Arc::strong_count(slot) < 4) && std::time::Instant::now() < deadline {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        panic!("the scan panics (expected by this test)")
                    },
                    |made: &u32| *made,
                )
            }))
            .is_err()
        })
    };
    wait_started.recv().unwrap();
    let scans = std::sync::Arc::new(AtomicUsize::new(0));
    let waiters: Vec<_> = (0..2)
        .map(|_| {
            let (flights, scans) = (flights.clone(), scans.clone());
            std::thread::spawn(move || {
                flights.run(
                    "root",
                    || {
                        scans.fetch_add(1, Ordering::SeqCst);
                        7
                    },
                    |made| *made,
                )
            })
        })
        .collect();
    assert!(owner.join().unwrap(), "the owner's scan panicked");
    for waiter in waiters {
        assert_eq!(waiter.join().unwrap(), 7, "a waiter of a flight whose owner panicked gets a value");
    }
    assert_eq!(scans.load(Ordering::SeqCst), 1, "one of the waiters scanned, the other waited for it");
    assert_eq!(flights.run("root", || unreachable!("the key is kept"), |made| *made), 7);
    assert_eq!(flights.slots.lock().unwrap().len(), 1);
}

/// Single-flight directory scan cache used while `ree run --batch` keeps the filesystem frozen:
/// parallel workers share one scan per root (including symlink/junction stages on Windows and Linux).
fn batch_listed(path: String) -> std::sync::Arc<ScanNode> {
    // Never block a rayon worker thread waiting on a scan that itself uses rayon.
    if rayon::current_thread_index().is_some() {
        return std::sync::Arc::new(scan(path));
    }
    static BATCH_LISTINGS: std::sync::OnceLock<ScanFlights<std::sync::Arc<ScanNode>>> = std::sync::OnceLock::new();
    let flights = BATCH_LISTINGS.get_or_init(|| crate::alloc::long_lived(ScanFlights::new));
    flights.run(
        &path,
        || {
            let node = scan(path.clone());
            crate::alloc::long_lived(|| std::sync::Arc::new(node.clone()))
        },
        Clone::clone,
    )
}

/// A project's files as a mount found them, kept for the mounts after it ([`crate::mount::DomTemplate`]): each mounted
/// tree's listing, each layout root's service directories, the project's JSON files (parsed), its data roots, whether a
/// mounted path names a directory, and the small files a mount reads whole (meta files, text, TOML, YAML and CSV
/// files). Each is taken from the file system the first time a mount asks for it and answered from here from then on:
/// what no mount reaches is never listed or read, and what one reached is not looked at again.
///
/// It is what `ree run --batch` keeps for its process while the file system is frozen, owned by a value instead: any
/// thread's mounts share it, and it goes when its last holder does.
#[derive(Default)]
pub struct TemplateFiles {
    listings: std::sync::Mutex<FxHashMap<String, std::sync::Arc<ScanNode>>>,
    /// By the root and the reflection that told which of its directories are services ([`Reflection::unique`]: not its
    /// address, which a later reflection of other classes may have)
    layout_roots: std::sync::Mutex<FxHashMap<(String, u64), Vec<(String, std::sync::Arc<ScanNode>)>>>,
    json: std::sync::Mutex<FxHashMap<String, Option<std::sync::Arc<serde_json::Value>>>>,
    data_roots: std::sync::Mutex<FxHashMap<String, CachedDataRoot>>,
    directories: std::sync::Mutex<FxHashMap<String, Result<bool, (std::io::ErrorKind, String)>>>,
    files: std::sync::Mutex<FxHashMap<String, Result<std::sync::Arc<[u8]>, (std::io::ErrorKind, String)>>>,
    metas: std::sync::Mutex<FxHashMap<(String, bool), Result<std::sync::Arc<CachedMeta>, String>>>,
    taken: std::sync::atomic::AtomicUsize,
    served: std::sync::atomic::AtomicUsize,
}

thread_local! {
    /// The template whose files this thread's mount reads now ([`TemplateFiles::using`])
    static TEMPLATE_FILES: std::cell::RefCell<Option<std::sync::Arc<TemplateFiles>>> = const { std::cell::RefCell::new(None) };
}

/// The template whose files this thread's mount reads ([`TemplateFiles::using`]). None while the thread notes what its
/// engine reads (crate::files: a noted run reads the files themselves, and its notes tell every one).
fn template_files() -> Option<std::sync::Arc<TemplateFiles>> {
    TEMPLATE_FILES.with(|files| files.borrow().clone()).filter(|_| !crate::files::is_noting())
}

/// A file a mount reads whole (a meta file, a text, TOML, YAML or CSV file): a template's copy, for a mount of one
fn read_mounted(path: &str) -> std::io::Result<Vec<u8>> {
    match template_files() {
        Some(files) => files.file(path),
        None => std::fs::read(path),
    }
}

impl TemplateFiles {
    /// A file larger than this is read each time, not kept
    const KEPT_FILE: usize = 1 << 20;

    /// Runs `f`, a mount or a part of one, with this thread's mount code reading the project's files through `self`
    pub fn using<T>(self: &std::sync::Arc<Self>, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<std::sync::Arc<TemplateFiles>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let previous = self.0.take();
                TEMPLATE_FILES.with(|files| *files.borrow_mut() = previous);
            }
        }
        let _restore = Restore(TEMPLATE_FILES.with(|files| files.borrow_mut().replace(self.clone())));
        f()
    }

    /// How many answers were taken from the file system (a tree listed, a file read)
    pub fn taken(&self) -> usize {
        self.taken.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many answers were given from what was kept
    pub fn served(&self) -> usize {
        self.served.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The kept answer for `key`, or `take`'s, kept (in the long-lived heap: it outlives the run that took it)
    fn answer<K: std::hash::Hash + Eq, V: Clone>(&self, map: &std::sync::Mutex<FxHashMap<K, V>>, key: K, take: impl FnOnce(&K) -> V) -> V {
        if let Some(found) = map.lock().unwrap_or_else(|poison| poison.into_inner()).get(&key) {
            self.served.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return found.clone();
        }
        let taken = take(&key);
        self.taken.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // (two threads that asked at once: the first answer kept is both's)
        crate::alloc::long_lived(|| map.lock().unwrap_or_else(|poison| poison.into_inner()).entry(key).or_insert(taken).clone())
    }

    fn listing(&self, path: String) -> std::sync::Arc<ScanNode> {
        self.answer(&self.listings, path, |path| {
            let node = listed_now(path.clone());
            crate::alloc::long_lived(|| std::sync::Arc::new((*node).clone()))
        })
    }

    fn layout_root(&self, root: &str, reflection: &Reflection) -> Vec<(String, std::sync::Arc<ScanNode>)> {
        self.answer(&self.layout_roots, (root.to_string(), reflection.unique()), |_| {
            let listed = scan_layout_root_uncached(root, reflection);
            crate::alloc::long_lived(|| listed.iter().map(|(name, node)| (name.clone(), std::sync::Arc::new((**node).clone()))).collect())
        })
    }

    fn json(&self, path: &str) -> Option<std::sync::Arc<serde_json::Value>> {
        self.answer(&self.json, path.to_string(), |path| {
            let read = read_json_now(path);
            crate::alloc::long_lived(|| read.map(|value| std::sync::Arc::new((*value).clone())))
        })
    }

    fn data_root(&self, project_root: &str) -> CachedDataRoot {
        self.answer(&self.data_roots, project_root.to_string(), |root| {
            let roots = project_data_roots(root);
            crate::alloc::long_lived(|| roots.clone())
        })
    }

    fn is_dir(&self, path: &str) -> std::io::Result<bool> {
        self.answer(&self.directories, path.to_string(), |path| {
            let kind = std::fs::metadata(path).map(|metadata| metadata.is_dir()).map_err(|error| (error.kind(), error.to_string()));
            crate::alloc::long_lived(|| kind.clone())
        })
        .map_err(|(kind, message)| std::io::Error::new(kind, message))
    }

    fn file(&self, path: &str) -> std::io::Result<Vec<u8>> {
        let kept = self.files.lock().unwrap_or_else(|poison| poison.into_inner()).get(path).cloned();
        let kept = match kept {
            Some(kept) => {
                self.served.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                kept
            }
            None => {
                let read = std::fs::read(path);
                self.taken.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                match read {
                    Ok(bytes) if bytes.len() > Self::KEPT_FILE => return Ok(bytes),
                    read => {
                        let kept = crate::alloc::long_lived(|| read.map(|bytes| std::sync::Arc::<[u8]>::from(bytes)).map_err(|error| (error.kind(), error.to_string())));
                        crate::alloc::long_lived(|| self.files.lock().unwrap_or_else(|poison| poison.into_inner()).entry(path.to_string()).or_insert(kept).clone())
                    }
                }
            }
        };
        kept.map(|bytes| bytes.to_vec()).map_err(|(kind, message)| std::io::Error::new(kind, message))
    }

    fn meta(&self, path: &str, directory: bool) -> Result<std::sync::Arc<CachedMeta>, String> {
        self.answer(&self.metas, (path.to_string(), directory), |(path, directory)| {
            let parsed = std::fs::read(path).map_err(|error| error.to_string()).and_then(|bytes| CachedMeta::parse(bytes, *directory).map(|(cached, _)| cached));
            crate::alloc::long_lived(|| match parsed {
                Ok(cached) => Ok(std::sync::Arc::new(cached.clone_long_lived())),
                Err(problem) => Err(problem),
            })
        })
    }
}

/// [`scan`] of a mounted tree: a template's, for a mount of one ([`TemplateFiles`]); else kept between VMs in a process
/// that keeps compiled modules ([`kept_listing`]).
fn listed(path: String) -> std::sync::Arc<ScanNode> {
    if let Some(files) = template_files() {
        return files.listing(path);
    }
    listed_now(path)
}

/// [`listed`], of the file system as it is now
fn listed_now(path: String) -> std::sync::Arc<ScanNode> {
    if crate::lua::modules::is_batch_frozen() {
        return batch_listed(path);
    }
    #[cfg(windows)]
    if crate::lua::modules::keeping_between_runs() {
        return kept_listing::listed(path);
    }
    std::sync::Arc::new(scan(path))
}

/// Listings kept while Windows reports no change below them and their path names the same directory. A kept listing is
/// answered only when nothing below changed before it was asked for: a change whose writer's call has returned is always
/// seen ([`Watch`]).
#[cfg(windows)]
mod kept_listing {
    use super::{FxHashMap, ScanNode, scan};
    use std::ffi::c_void;
    use std::fs::File;
    use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
    use std::sync::{Arc, Mutex, OnceLock};

    #[repr(C)]
    #[derive(Default)]
    struct FileInformation {
        attributes: u32,
        created: [u32; 2],
        accessed: [u32; 2],
        written: [u32; 2],
        volume: u32,
        size: [u32; 2],
        links: u32,
        index_high: u32,
        index_low: u32,
    }

    /// Windows' OVERLAPPED
    #[repr(C)]
    #[derive(Default)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: [u32; 2],
        event: usize,
    }

    unsafe extern "system" {
        fn CreateIoCompletionPort(file: *mut c_void, port: *mut c_void, key: usize, threads: u32) -> *mut c_void;
        fn ReadDirectoryChangesW(directory: *mut c_void, buffer: *mut c_void, length: u32, subtree: i32, filter: u32, returned: *mut u32, request: *mut Overlapped, routine: *mut c_void) -> i32;
        fn GetQueuedCompletionStatus(port: *mut c_void, bytes: *mut u32, key: *mut usize, request: *mut *mut Overlapped, milliseconds: u32) -> i32;
        fn GetLastError() -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetDriveTypeW(root: *const u16) -> u32;
        fn GetFileInformationByHandle(file: *mut c_void, information: *mut FileInformation) -> i32;
    }

    const WAIT_TIMEOUT: u32 = 0x102;
    const DRIVE_FIXED: u32 = 3;
    const FILE_LIST_DIRECTORY: u32 = 0x1;
    /// Opens a directory
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    /// File and directory names, attributes, sizes and last-write times anywhere below
    const CHANGES: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x10;
    /// A port gives out no packet while as many threads as its limit looked at it and run on, so it has none: with a
    /// limit a change is not seen by one thread for as long as the others work (with 0, the processors, measured with a
    /// few threads more than them)
    const NO_THREAD_LIMIT: u32 = i32::MAX as u32;

    /// A watch on a directory's tree: whether anything below changed since it was opened.
    ///
    /// The file system reports a change within the call that makes it (a write as its file is closed), and a completion
    /// port takes the report there, so the next look finds it, on whatever thread. A `FindFirstChangeNotificationW` handle
    /// does not give that: the system signals it on the thread that opened it, when that thread next runs. A look from
    /// another thread then found nothing for a while after the change (measured: up to 20 ms on a PC with processors to
    /// spare, 622 ms on a loaded one, 2.5 s with that thread kept from running), and a mount missed a file added before it.
    struct Watch {
        /// None once Drop closed it
        directory: Option<File>,
        port: *mut c_void,
        /// The request for changes (a box's), the system's until its packet was taken from the port; null from then on
        request: *mut Overlapped,
        changed: bool,
    }

    // SAFETY: the handles and the request belong to the process, not to a thread, and are used only through `&mut Watch`
    unsafe impl Send for Watch {}

    impl Watch {
        /// Of `path`'s tree, on a local fixed drive only (a share may not report changes, and reports them late).
        fn open(path: &str) -> Option<Watch> {
            let absolute = std::path::absolute(path).ok()?;
            let absolute = absolute.to_str()?;
            let drive = absolute.as_bytes();
            if absolute.len() > 240 || drive.len() < 3 || drive[1] != b':' || !matches!(drive[2], b'\\' | b'/') {
                return None;
            }
            let root: Vec<u16> = std::ffi::OsStr::new(&format!("{}:\\", drive[0] as char)).encode_wide().chain([0]).collect();
            if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
                return None;
            }
            let directory = std::fs::OpenOptions::new().access_mode(FILE_LIST_DIRECTORY).share_mode(7).custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED).open(absolute).ok()?;
            let handle = directory.as_raw_handle().cast();
            let port = unsafe { CreateIoCompletionPort(handle, std::ptr::null_mut(), 0, NO_THREAD_LIMIT) };
            if port.is_null() {
                return None;
            }
            let mut watch = Watch { directory: Some(directory), port, request: std::ptr::null_mut(), changed: false };
            let request = Box::into_raw(crate::alloc::long_lived(Box::<Overlapped>::default));
            // SAFETY: the request is let go of only once its packet was taken ([`Watch::ended`]). It has no buffer: only
            // whether something changed is asked, not what
            if unsafe { ReadDirectoryChangesW(handle, std::ptr::null_mut(), 0, 1, CHANGES, std::ptr::null_mut(), request, std::ptr::null_mut()) } == 0 {
                // SAFETY: refused, so it is not the system's, and no packet comes
                drop(unsafe { Box::from_raw(request) });
                return None;
            }
            watch.request = request;
            Some(watch)
        }

        /// Whether the request ended: its packet is on the port, or comes within `milliseconds`.
        fn ended(&mut self, milliseconds: u32) -> bool {
            if self.request.is_null() {
                return true;
            }
            let (mut bytes, mut key, mut taken) = (0, 0, std::ptr::null_mut());
            let status = unsafe { GetQueuedCompletionStatus(self.port, &mut bytes, &mut key, &mut taken, milliseconds) };
            if taken.is_null() {
                // (nothing has come; a port that cannot be read tells nothing: its listing is not answered again)
                self.changed |= status == 0 && unsafe { GetLastError() } != WAIT_TIMEOUT;
                return false;
            }
            self.changed = true;
            // SAFETY: its packet was taken: the system is done with it
            drop(unsafe { Box::from_raw(std::mem::replace(&mut self.request, std::ptr::null_mut())) });
            true
        }

        /// Whether anything below the directory changed since the watch was opened (from then on).
        fn changed(&mut self) -> bool {
            self.ended(0);
            self.changed
        }
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            // (closing the directory ends the request: its packet is on the port then. Should it not end, its memory stays
            // the system's)
            self.directory = None;
            self.ended(1000);
            unsafe { CloseHandle(self.port) };
        }
    }

    struct Kept {
        watch: Watch,
        id: (u32, u64),
        node: Arc<ScanNode>,
    }

    static KEPT: OnceLock<Mutex<FxHashMap<String, Kept>>> = OnceLock::new();

    /// The volume and file index of an open directory.
    fn id(directory: &File) -> Option<(u32, u64)> {
        let mut information = FileInformation::default();
        if unsafe { GetFileInformationByHandle(directory.as_raw_handle().cast(), &mut information) } == 0 || information.attributes & 0x10 == 0 {
            return None;
        }
        Some((information.volume, (u64::from(information.index_high) << 32) | u64::from(information.index_low)))
    }

    /// The volume and file index of the directory `path` names now.
    fn directory_id(path: &str) -> Option<(u32, u64)> {
        // (no access asked, every share allowed)
        id(&std::fs::OpenOptions::new().access_mode(0).share_mode(7).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path).ok()?)
    }

    pub(super) fn listed(path: String) -> Arc<ScanNode> {
        let Some(id) = directory_id(&path) else { return Arc::new(scan(path)) };
        let kept = KEPT.get_or_init(|| crate::alloc::long_lived(Default::default));
        if let Ok(mut map) = kept.lock() {
            if let Some(entry) = map.get_mut(&path).filter(|entry| entry.id == id) {
                if !entry.watch.changed() {
                    return entry.node.clone();
                }
            }
        }
        // The watch starts before the listing, so a change made while it lists shows next time
        let Some(watch) = Watch::open(&path) else { return Arc::new(scan(path)) };
        let node = scan(path.clone());
        if node.linked {
            return Arc::new(node);
        }
        let shared = crate::alloc::long_lived(|| Arc::new(node.clone()));
        let replaced = match kept.lock() {
            Ok(mut map) => crate::alloc::long_lived(|| map.insert(path, Kept { watch, id, node: shared.clone() })),
            Err(_) => None,
        };
        // (its watch is closed with the map let go of)
        drop(replaced);
        shared
    }

    #[test]
    fn a_kept_listing_follows_every_change_below_it() {
        let root = std::env::temp_dir().join(format!("ree-kept-listing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(root.with_extension("old"));
        let path = root.to_string_lossy().replace('\\', "/");
        std::fs::create_dir_all(root.join("Folder")).unwrap();
        std::fs::write(root.join("Folder/a.luau"), "return 1").unwrap();
        let names = |node: &ScanNode| node.dirs["Folder"].entries.to_vec();
        assert_eq!(names(&listed(path.clone())), ["a.luau"]);
        assert_eq!(names(&listed(path.clone())), ["a.luau"]);
        std::fs::write(root.join("Folder/b.luau"), "return 2").unwrap();
        assert_eq!(names(&listed(path.clone())), ["a.luau", "b.luau"]);
        std::fs::remove_file(root.join("Folder/a.luau")).unwrap();
        assert_eq!(names(&listed(path.clone())), ["b.luau"]);
        std::fs::rename(&root, root.with_extension("old")).unwrap();
        std::fs::create_dir_all(root.join("Folder")).unwrap();
        assert!(names(&listed(path.clone())).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(root.with_extension("old")).unwrap();
    }

    #[cfg(test)]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut c_void;
        fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
    }
    #[cfg(test)]
    const PRIORITY_IDLE: i32 = -15;
    #[cfg(test)]
    const PRIORITY_NORMAL: i32 = 0;
    #[cfg(test)]
    const PRIORITY_HIGHEST: i32 = 2;

    /// A folder of its own for a test, `Folder/a.luau` in it: its path and the one listed
    #[cfg(test)]
    fn folder(tag: &str) -> (std::path::PathBuf, String) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("ree-kept-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(root.join("Folder")).unwrap();
        std::fs::write(root.join("Folder/a.luau"), "return 1").unwrap();
        let path = root.to_string_lossy().replace('\\', "/");
        (root, path)
    }

    /// The folder's listing, listed until it is kept: the first listing of a folder just written closes directories whose
    /// times the file system then reports, and that listing's watch is done with
    #[cfg(test)]
    fn kept(path: &str) -> Arc<ScanNode> {
        let mut node = listed(path.to_string());
        for _ in 0..100 {
            let again = listed(path.to_string());
            if Arc::ptr_eq(&node, &again) {
                break;
            }
            node = again;
        }
        node
    }

    /// A change is seen at the first look after it, whatever the thread that listed the directory does. Here that thread
    /// is kept from running from before the change until after the look: at idle priority on one processor, where a
    /// thread far above it never waits. (A `FindFirstChangeNotificationW` watch, which the thread that opened it signals,
    /// saw nothing: `left: ["a.luau"]`.)
    #[test]
    fn a_kept_listing_sees_a_change_while_the_thread_that_listed_does_not_run() {
        use std::sync::atomic::{AtomicBool, Ordering};
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut c_void;
            fn GetProcessAffinityMask(process: *mut c_void, process_mask: *mut usize, system_mask: *mut usize) -> i32;
            fn SetThreadAffinityMask(thread: *mut c_void, mask: usize) -> usize;
        }
        let (mut processors, mut system) = (0usize, 0usize);
        assert_ne!(unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut processors, &mut system) }, 0);
        if processors.count_ones() < 2 {
            return; // (the thread that never waits would keep this one from running too)
        }
        let processor = 1usize << processors.ilog2();
        let (root, path) = folder("starved");
        let names = |node: &ScanNode| node.dirs["Folder"].entries.to_vec();
        let (listed_send, listed_now) = std::sync::mpsc::channel();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let lister = {
            let path = path.clone();
            std::thread::spawn(move || {
                unsafe { SetThreadAffinityMask(GetCurrentThread(), processor) };
                listed_send.send(kept(&path)).unwrap();
                let _ = ended.recv();
            })
        };
        assert_eq!(names(&listed_now.recv().unwrap()), ["a.luau"]);
        unsafe { SetThreadPriority(lister.as_raw_handle().cast(), PRIORITY_IDLE) };
        let (spinning, stop) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let spinner = {
            let (spinning, stop) = (spinning.clone(), stop.clone());
            std::thread::spawn(move || {
                unsafe { SetThreadAffinityMask(GetCurrentThread(), processor) };
                unsafe { SetThreadPriority(GetCurrentThread(), PRIORITY_HIGHEST) };
                spinning.store(true, Ordering::SeqCst);
                while !stop.load(Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
            })
        };
        while !spinning.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        std::fs::write(root.join("Folder/b.luau"), "return 2").unwrap();
        let seen = names(&listed(path));
        stop.store(true, Ordering::SeqCst);
        spinner.join().unwrap();
        unsafe { SetThreadPriority(lister.as_raw_handle().cast(), PRIORITY_NORMAL) };
        end.send(()).unwrap();
        lister.join().unwrap();
        assert_eq!(seen, ["a.luau", "b.luau"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A change is seen at the first look after it, however many threads looked before it and run on: more than there are
    /// processors here. (A port with a thread limit, the default one included, saw nothing: `left: ["a.luau"]`.)
    #[test]
    fn a_kept_listing_sees_a_change_while_the_threads_that_looked_run_on() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let (root, path) = folder("running");
        let names = |node: &ScanNode| node.dirs["Folder"].entries.to_vec();
        kept(&path);
        let threads = std::thread::available_parallelism().map_or(1, |count| count.get()) + 4;
        let (looked, stop) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
        let lookers: Vec<_> = (0..threads)
            .map(|_| {
                let (path, looked, stop) = (path.clone(), looked.clone(), stop.clone());
                std::thread::spawn(move || {
                    listed(path);
                    looked.fetch_add(1, Ordering::SeqCst);
                    // (it runs on, or is ready to, and takes no processor from anything else)
                    unsafe { SetThreadPriority(GetCurrentThread(), PRIORITY_IDLE) };
                    while !stop.load(Ordering::SeqCst) {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
        while looked.load(Ordering::SeqCst) < threads {
            std::thread::yield_now();
        }
        std::fs::write(root.join("Folder/b.luau"), "return 2").unwrap();
        let seen = names(&listed(path));
        stop.store(true, Ordering::SeqCst);
        for looker in lookers {
            unsafe { SetThreadPriority(looker.as_raw_handle().cast(), PRIORITY_NORMAL) };
            looker.join().unwrap();
        }
        assert_eq!(seen, ["a.luau", "b.luau"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A listing is kept past the end of the thread that made it (a service's job runs on a thread of its own), and
    /// follows the changes made after it.
    #[test]
    fn a_kept_listing_outlives_the_thread_that_listed() {
        let (root, path) = folder("ended");
        let on_a_thread = || {
            let path = path.clone();
            std::thread::spawn(move || listed(path)).join().unwrap()
        };
        // (a few tries: anything else on the machine that touches the folder has it listed again)
        assert!((0..20).any(|_| Arc::ptr_eq(&on_a_thread(), &on_a_thread())), "a listing made by a thread that ended is answered again");
        std::fs::rename(root.join("Folder/a.luau"), root.join("Folder/c.luau")).unwrap();
        assert_eq!(on_a_thread().dirs["Folder"].entries.to_vec(), ["c.luau"]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}

/// A script file's instance name and kind ([`SCRIPT_SUFFIXES`]). Rojo strips a `.server` / `.client` / `.plugin` suffix whole, so
/// `.server.luau` is a Script named "", and names a module by its file stem, so `.luau` is a ModuleScript named ".luau" (`rojo
/// build` 7.6.1 and 7.7.0-rc.1).
fn script_info(file_name: &str) -> Option<(&str, ScriptKind)> {
    for &(suffix, kind) in SCRIPT_SUFFIXES {
        if file_name.ends_with(suffix) {
            let stem = &file_name[..file_name.len() - suffix.len()];
            return Some((if stem.is_empty() && kind == ScriptKind::Module { file_name } else { stem }, kind));
        }
    }
    None
}

/// Gives `script`, a script a file made, the RunContext its kind has ([`ScriptKind::class`]), unless it is no Script (a name an
/// earlier root's instance of another class holds)
fn set_run_context(state: &mut State, reflection: &Reflection, mount: &mut MountCounts, script: InstanceId, run_context: RunContextKind) {
    let ids = mount.ids(reflection);
    if let (Some(property), true) = (ids.run_context, reflection.is_k(state.dom.at(script).class, KClass::Script))
        && let Some(item) = ids.run_context_item(run_context)
    {
        core::raw_set_silent(state, reflection, script, property, Value::EnumItem(item));
    }
}

/// Byte-borrowed wrapper around [`Str`] for zero-allocation `&[u8]` lookups in [`ChildIndex`].
#[derive(Clone)]
struct ChildKey(Str);

impl std::borrow::Borrow<[u8]> for ChildKey {
    #[inline]
    fn borrow(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl PartialEq for ChildKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0.as_bytes() == other.0.as_bytes()
    }
}

impl Eq for ChildKey {}

impl std::hash::Hash for ChildKey {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.as_bytes().hash(state);
    }
}

/// A directory listing's pre-existing children as its entries mount: only children `parent` already had before this listing
/// started can be merged into (`ensure_child_indexed`). Rojo keeps every entry of a directory: two entries of one name
/// (`foo.luau` and `foo/`, `foo.json` and `foo.txt`) are two children (`rojo build` 7.6.1 and 7.7.0-rc.1), so children created
/// during this listing are never merged into by later entries; one an earlier root or snapshot made is still the entry's to
/// merge into.
struct ChildIndex {
    /// The children `parent` had before this directory listing started
    existing: Vec<InstanceId>,
    /// First pre-existing child of each name when `existing.len() >= 16`
    by_name: Option<FxHashMap<ChildKey, InstanceId>>,
    /// Pre-existing children already taken when `by_name` is used (smaller dirs remove taken ids from `existing`)
    claimed: FxHashSet<InstanceId>,
    /// Remaining unclaimed pre-existing children
    unclaimed: usize,
    /// The children an entry's script replaced, each with its replacement (old, new)
    replaced: Vec<(InstanceId, InstanceId)>,
}

impl ChildIndex {
    fn new(state: &State, parent: InstanceId) -> Self {
        let children = &state.dom.at(parent).children;
        if children.is_empty() {
            return ChildIndex { existing: Vec::new(), by_name: None, claimed: FxHashSet::default(), unclaimed: 0, replaced: Vec::new() };
        }
        let existing: Vec<InstanceId> = children.iter().copied().collect();
        let unclaimed = existing.len();
        let by_name = (unclaimed >= 16).then(|| {
            let mut by_name = FxHashMap::with_capacity_and_hasher(unclaimed, Default::default());
            for &child in &existing {
                by_name.entry(ChildKey(state.dom.at(child).name.clone())).or_insert(child);
            }
            by_name
        });
        ChildIndex { existing, by_name, claimed: FxHashSet::default(), unclaimed, replaced: Vec::new() }
    }

    /// The child named `name` an entry of this listing mounts into: the first pre-existing child no earlier entry took
    #[inline]
    fn get(&self, state: &State, name: &str) -> Option<InstanceId> {
        if self.unclaimed == 0 {
            return None;
        }
        let Some(by_name) = &self.by_name else {
            return self.existing.iter().copied().find(|&child| state.dom.at(child).name.as_bytes() == name.as_bytes());
        };
        let first = by_name.get(name.as_bytes()).copied()?;
        if !self.claimed.contains(&first) {
            return Some(first);
        }
        self.existing.iter().copied().find(|child| !self.claimed.contains(child) && state.dom.at(*child).name.as_bytes() == name.as_bytes())
    }

    /// Marks pre-existing child `existing` taken by an entry of this listing (`replacement`: the child that replaced it)
    fn claim_existing(&mut self, existing: InstanceId, replacement: Option<InstanceId>) {
        self.unclaimed -= 1;
        if let Some(new) = replacement {
            self.replaced.push((existing, new));
        }
        if self.by_name.is_some() {
            self.claimed.insert(existing);
        } else if let Some(pos) = self.existing.iter().position(|&id| id == existing) {
            self.existing.remove(pos);
        }
    }
}

#[inline]
fn resolve_mount_class(reflection: &Reflection, class_name: &str) -> Option<ClassId> {
    match class_name {
        "Folder" => reflection.k(KClass::Folder),
        "ModuleScript" => reflection.k(KClass::ModuleScript),
        "Script" => reflection.k(KClass::Script),
        "LocalScript" => reflection.k(KClass::LocalScript),
        _ => reflection.class_id(class_name),
    }
}

/// EnsureChild: the existing child for a mounted entry, or a new one (scripts replace plain
/// folders of an earlier root, keeping their children).
fn ensure_child(state: &mut State, reflection: &Reflection, parent: InstanceId, name: &str, class_name: &str, mount: &mut MountCounts) -> InstanceId {
    ensure_child_indexed(state, reflection, parent, name, class_name, mount, None)
}

fn ensure_child_indexed(
    state: &mut State,
    reflection: &Reflection,
    parent: InstanceId,
    name: &str,
    class_name: &str,
    mount: &mut MountCounts,
    index: Option<&mut ChildIndex>,
) -> InstanceId {
    ensure_child_opt_class(state, reflection, parent, name, resolve_mount_class(reflection, class_name), mount, index)
}

fn ensure_child_class_indexed(
    state: &mut State,
    reflection: &Reflection,
    parent: InstanceId,
    name: &str,
    class: ClassId,
    mount: &mut MountCounts,
    index: Option<&mut ChildIndex>,
) -> InstanceId {
    ensure_child_opt_class(state, reflection, parent, name, Some(class), mount, index)
}

fn ensure_child_opt_class(
    state: &mut State,
    reflection: &Reflection,
    parent: InstanceId,
    name: &str,
    target: Option<ClassId>,
    mount: &mut MountCounts,
    mut index: Option<&mut ChildIndex>,
) -> InstanceId {
    let found = match &index {
        Some(idx) => idx.get(state, name),
        None => find_child(state, parent, name),
    };
    match found {
        Some(existing) => {
            let (child, replacement) = if let Some(target) = target {
                let existing_class = state.dom.at(existing).class;
                let existing_is_script = reflection.is_k(existing_class, KClass::LuaSourceContainer);
                let wants_script = reflection.is_k(target, KClass::LuaSourceContainer);
                let replaces_folder = !existing_is_script && wants_script && Some(existing_class) == reflection.k(KClass::Folder);
                if existing_class != target && ((existing_is_script && wants_script) || replaces_folder) {
                    let replacement = core::create_named(state, reflection, target, name);
                    state.dom.hand_children(existing, replacement);
                    state.dom.replace_child(parent, existing, replacement);
                    (replacement, Some(replacement))
                } else {
                    if wants_script && !existing_is_script && existing_class != target {
                        mount.conflicts += 1;
                    }
                    (existing, None)
                }
            } else {
                (existing, None)
            };
            if let Some(idx) = index.as_deref_mut() {
                idx.claim_existing(existing, replacement);
            }
            child
        }
        None => {
            let class = target.expect("mounted class");
            let created = core::create_named(state, reflection, class, name);
            state.dom.attach(created, parent);
            mount.created += 1;
            created
        }
    }
}

/// A scanned directory's entries mounted as the children of `instance`, in the listing's order ([`sort_listing`]).
fn mount_directory(engine: &Engine, node: &ScanNode, instance: InstanceId, mount: &mut MountCounts, relative: &str) {
    let mut relative_buf = relative.to_string();
    mount_directory_buf(engine, node, instance, mount, &mut relative_buf);
}

fn mount_directory_buf(engine: &Engine, node: &ScanNode, instance: InstanceId, mount: &mut MountCounts, relative: &mut String) {
    let has_loops = !node.loops.is_empty();
    let has_dirs = !node.dirs.is_empty();
    let mut child_index = Some(ChildIndex::new(&engine.state.borrow(), instance));
    // (while roots mount over one another: the child each entry made or took, [`merge_listed`])
    let mut made = match engine.state.borrow_mut().project.listed.as_mut() {
        Some(listed) => Some(listed.spare.pop().unwrap_or_default()),
        None => None,
    };
    let mut full_path = String::new();
    let mut prefix_len = 0usize;
    let ignored = engine.state.borrow().project.ignored.clone();
    let mut left_out = ignored.as_deref().map(|rules| LeftOut::new(rules, &node.path));
    for (index, entry) in node.entries.iter().enumerate() {
        if left_out.as_mut().is_some_and(|left_out| left_out.has(entry)) {
            continue;
        }
        if has_loops {
            if let Some((_, above)) = node.loops.iter().find(|(name, _)| name == entry) {
                engine.warn(format!("{}/{entry}: a link back to {above}, which would hold itself; not mounted", node.path));
                continue;
            }
        }
        if has_dirs && may_be_directory(entry) {
            if let Some(child_node) = node.dirs.get(entry) {
                let rel_len = relative.len();
                if rel_len > 0 {
                    relative.push('/');
                }
                relative.push_str(entry);
                let child = match nested_project(engine, child_node) {
                    // Named by the project's `name`, else by its directory (Rojo's src/project.rs, Project::set_file_name)
                    Some(valid) => {
                        let name = valid.project.get("name").and_then(serde_json::Value::as_str).unwrap_or(entry);
                        mount_nested_project(engine, child_node, &valid, instance, name, mount, relative, child_index.as_mut())
                    }
                    None => mount_plain_directory_as(engine, child_node, instance, entry, mount, relative, child_index.as_mut()),
                };
                relative.truncate(rel_len);
                if let Some(made) = made.as_mut() {
                    made.push((index as u32, child));
                }
                continue;
            }
        }
        // (Rojo's JSON rule leaves out `*.meta.json`, in that case alone: `x.Meta.json` is a JSON module "x.Meta"; a directory's
        // own default.project.json made it that project, or, one ree could not follow, is no entry of its plain mount)
        if is_init_entry(entry) || entry.ends_with(".meta.json") || opens_as(entry, "default.project.json") {
            continue;
        }
        if prefix_len == 0 {
            full_path.reserve(node.path.len() + 64);
            full_path.push_str(&node.path);
            full_path.push('/');
            prefix_len = full_path.len();
        } else {
            full_path.truncate(prefix_len);
        }
        full_path.push_str(entry);
        let child = mount_file(engine, &full_path, entry, None, instance, mount, child_index.as_mut(), Some(node));
        if let (Some(made), Some(child)) = (made.as_mut(), child) {
            made.push((index as u32, child));
        }
    }
    if let Some(mut made) = made {
        if !made.is_empty() {
            let replaced = child_index.map(|index| index.replaced).unwrap_or_default();
            merge_listed(engine, node, instance, &made, &replaced);
        }
        made.clear();
        if let Some(listed) = engine.state.borrow_mut().project.listed.as_mut() {
            listed.spare.push(made);
        }
    }
}

/// While roots mount over one another ([`begin_root_listings`]): the children the entries of `node` made or took below
/// `instance` (`made`: each with its entry's index) take their places among those an earlier root's listing of the same
/// directory made there, as one listing of both roots' entries would order them ([`sort_listing`]; the earlier root's first
/// where two names are the same, and a child two entries share where the first of them puts it). Children nothing listed
/// made (a snapshot's, a Studio name's) keep their places. `replaced`: earlier children a script of this listing replaced.
fn merge_listed(engine: &Engine, node: &ScanNode, instance: InstanceId, made: &[(u32, InstanceId)], replaced: &[(InstanceId, InstanceId)]) {
    let mut state = engine.state.borrow_mut();
    let state = &mut *state;
    let Some(listed) = state.project.listed.as_deref_mut() else { return };
    let earlier = listed.runs.get(&instance).copied();
    listed.reserve(made.len() + earlier.map_or(0, |(_, length)| length as usize));
    let listing = listed.listings.len() as u32;
    listed.listings.push(node.entries.clone());
    let start = listed.made.len();
    let Some((earlier, length)) = earlier else {
        listed.made.extend(made.iter().map(|&(index, child)| (listing, index, child)));
        listed.runs.insert(instance, (start as u32, made.len() as u32));
        return;
    };
    // (the merged run goes after everything: the earlier one is left unused)
    let (earlier, length) = (earlier as usize, length as usize);
    let (mut a, mut b) = (0, 0);
    while a < length || b < made.len() {
        if b >= made.len() || (a < length && listed.name(listed.made[earlier + a]) <= node.entries[made[b].0 as usize].as_str()) {
            let (old_listing, index, mut child) = listed.made[earlier + a];
            if let Some(&(_, new)) = replaced.iter().find(|(old, _)| *old == child) {
                child = new;
            }
            listed.made.push((old_listing, index, child));
            a += 1;
        } else {
            listed.made.push((listing, made[b].0, made[b].1));
            b += 1;
        }
    }
    listed.runs.insert(instance, (start as u32, (length + made.len()) as u32));
    let merged = &listed.made[start..];
    // (each child once, where its first entry puts it, and only those still below `instance`)
    let mut seen: FxHashSet<InstanceId> = FxHashSet::default();
    let order: Vec<InstanceId> = merged.iter().map(|&(_, _, child)| child).filter(|&child| state.dom.get(child).is_some_and(|it| it.parent == Some(instance)) && seen.insert(child)).collect();
    let current: Vec<InstanceId> = state.dom.at(instance).children.iter().copied().collect();
    let mut next = order.iter();
    let reordered: Vec<InstanceId> = current.iter().map(|&child| if seen.contains(&child) { *next.next().unwrap_or(&child) } else { child }).collect();
    if reordered != current {
        state.dom.reorder_children(instance, &reordered);
        let parent = state.dom.at_mut(instance);
        parent.child_version = parent.child_version.wrapping_add(1);
        state.dom.structure_version += 1;
    }
}

/// A scanned directory mounted as the child `name` of `parent` (a project node's name, which Rojo keeps for a
/// `$path` target): as the project its `default.project.json` holds, else by its own init scripts and contents.
fn mount_directory_as(
    engine: &Engine,
    node: &ScanNode,
    parent: InstanceId,
    name: &str,
    mount: &mut MountCounts,
    relative: &str,
    parent_index: Option<&mut ChildIndex>,
) -> InstanceId {
    let mut relative_buf = relative.to_string();
    match nested_project(engine, node) {
        Some(valid) => mount_nested_project(engine, node, &valid, parent, name, mount, &mut relative_buf, parent_index),
        None => mount_plain_directory_as(engine, node, parent, name, mount, &mut relative_buf, parent_index),
    }
}

/// A validated nested Rojo project file (`default.project.json` or `*.project.json`): its parsed JSON, `emitLegacyScripts`,
/// and compiled `globIgnorePaths`. Keyed by `Arc::ptr_eq(&cached.project, &project)` so edits invalidate automatically.
#[derive(Clone)]
struct ValidatedProject {
    project: std::sync::Arc<serde_json::Value>,
    emit: bool,
    globs: std::sync::Arc<[std::sync::Arc<ignore_paths::Glob>]>,
}

fn validate_project_cached(project: std::sync::Arc<serde_json::Value>, path: &str) -> Result<ValidatedProject, String> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<FxHashMap<String, ValidatedProject>>> = OnceLock::new();
    let keep = crate::lua::modules::keeping_between_runs() || template_files().is_some();
    if keep {
        let cache = CACHE.get_or_init(|| crate::alloc::long_lived(Default::default));
        if let Ok(map) = cache.lock() {
            if let Some(found) = map.get(path).filter(|entry| std::sync::Arc::ptr_eq(&entry.project, &project)) {
                return Ok(found.clone());
            }
        }
        let (emit, globs) = crate::alloc::long_lived(|| project_problem(&project, path))?;
        let validated = ValidatedProject { project, emit, globs };
        if let Ok(mut map) = cache.lock() {
            crate::alloc::long_lived(|| map.insert(path.to_string(), validated.clone()));
        }
        return Ok(validated);
    }
    let (emit, globs) = project_problem(&project, path)?;
    Ok(ValidatedProject { project, emit, globs })
}

/// A directory's `default.project.json`: Rojo mounts the directory as that project "instead of anything else in the
/// directory" (rojo.space/docs/v7/sync-details/#projects), init scripts included. Wally packages each ship one.
/// None, reported, for a file that isn't a project.
fn nested_project(engine: &Engine, node: &ScanNode) -> Option<ValidatedProject> {
    let file = &node.entries[node.default_project? as usize];
    let path = format!("{}/{file}", node.path);
    let Some(project) = read_json(&path).filter(|project| project.get("tree").is_some_and(serde_json::Value::is_object)) else {
        engine.warn(format!("{path}: not a project ree can read (JSON with a \"tree\" object); the directory mounts as it is"));
        return None;
    };
    match validate_project_cached(project, &path) {
        Ok(validated) => Some(validated),
        Err(problem) => {
            engine.warn(format!("{path}: not a valid Rojo project ({problem}; Rojo refuses the build); the directory mounts as it is"));
            None
        }
    }
}

/// Runs `f`, a part of a mount, with what `ignored` names left out
fn with_ignored<T>(engine: &Engine, ignored: Option<Rc<[IgnoreRule]>>, f: impl FnOnce() -> T) -> T {
    let before = std::mem::replace(&mut engine.state.borrow_mut().project.ignored, ignored);
    let result = f();
    engine.state.borrow_mut().project.ignored = before;
    result
}

/// Runs `f`, which mounts a project in `folder`, with its compiled `globs` left out too
fn with_project_globs<T>(engine: &Engine, globs: &[std::sync::Arc<ignore_paths::Glob>], folder: &str, f: impl FnOnce() -> T) -> T {
    if globs.is_empty() {
        return f();
    }
    let around = engine.state.borrow().project.ignored.clone();
    let own = globs.iter().map(|glob| IgnoreRule::of_project(glob.clone(), folder));
    let ignored = around.as_deref().unwrap_or_default().iter().cloned().chain(own).collect();
    with_ignored(engine, Some(ignored), f)
}

/// How many projects a project can sit inside, the depth where roblox-ui-renderer's cli/rojo.mjs stops
const MAX_PROJECT_NESTING: u32 = 32;
/// How many projects one mount follows, far more than a game's packages: a tree's child nodes can each `$path` to the same
/// project, which doubles the mounts at every level within [`MAX_PROJECT_NESTING`]
const MAX_PROJECTS_PER_MOUNT: u32 = 10_000;

/// A nested project's tree mounted as the child `name` of `parent`. One whose `$path` is refused or names nothing mounts
/// the directory as it is; one past a limit above is left an empty Folder, reported.
#[allow(clippy::too_many_arguments)]
fn mount_nested_project(
    engine: &Engine,
    node: &ScanNode,
    valid: &ValidatedProject,
    parent: InstanceId,
    name: &str,
    mount: &mut MountCounts,
    relative: &mut String,
    mut parent_index: Option<&mut ChildIndex>,
) -> InstanceId {
    let stopped = if mount.project_depth > MAX_PROJECT_NESTING {
        Some(format!("project nesting too deep (past {MAX_PROJECT_NESTING} levels)"))
    } else if mount.projects >= MAX_PROJECTS_PER_MOUNT {
        Some(format!("more than {MAX_PROJECTS_PER_MOUNT} projects in one mount"))
    } else {
        None
    };
    if let Some(reason) = stopped {
        engine.warn(format!("{}/default.project.json: {reason}; not mounted", node.path));
        return ensure_child_indexed(&mut engine.state.borrow_mut(), &engine.reflection, parent, name, "Folder", mount, parent_index);
    }
    mount.projects += 1;
    mount.project_depth += 1;
    let project_file = format!("{}/default.project.json", node.path);
    let mounted = with_project_globs(engine, &valid.globs, &node.path, || {
        let tree = valid.project.get("tree").and_then(serde_json::Value::as_object)?;
        with_legacy_scripts(mount, valid.emit, |mount| mount_project_node(engine, node, &project_file, tree, parent, name, mount, relative, parent_index.as_deref_mut()))
    });
    let instance = match mounted {
        Some(instance) => instance,
        None => mount_plain_directory_as(engine, node, parent, name, mount, relative, parent_index),
    };
    mount.project_depth -= 1;
    instance
}

/// Whether a `$path` (split into `segments`) could name something outside its project file's folder: absolute (a leading
/// slash, which a UNC path has, or a drive) or with a `..` segment. Project files can come from third-party packages.
fn leaves_project_folder(path: &str, segments: &[&str]) -> bool {
    path.starts_with(['/', '\\']) || matches!(path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic()) || segments.contains(&"..")
}

/// The target of a `$path` (`path`, split into `segments`), mounted as the child `name` of `parent`. It is looked up only in
/// `base`'s listing, which holds nothing outside the project's folder. None when the listing has no such target.
#[allow(clippy::too_many_arguments)]
fn mount_listed_path(
    engine: &Engine,
    base: &ScanNode,
    path: &str,
    segments: &[&str],
    parent: InstanceId,
    name: &str,
    mount: &mut MountCounts,
    relative: &str,
    parent_index: Option<&mut ChildIndex>,
) -> Option<InstanceId> {
    // (the projects' `globIgnorePaths` as they are where the `$path` leads)
    let along = |path: &Path, target: &ScanNode| engine.state.borrow().project.ignored.as_deref().map(|rules| ignore_paths::along(rules, &base.path, path, &target.path));
    let path = Path::new(path);
    let Some((last, folders)) = segments.split_last() else {
        let mut relative_buf = relative.to_string();
        return Some(with_ignored(engine, along(path, base), || mount_plain_directory_as(engine, base, parent, name, mount, &mut relative_buf, parent_index)));
    };
    let folder = folders.iter().try_fold(base, |dir, segment| dir.dirs.get(*segment))?;
    if let Some(dir) = folder.dirs.get(*last) {
        return Some(with_ignored(engine, along(path, dir), || mount_directory_as(engine, dir, parent, name, mount, relative, parent_index)));
    }
    if !folder.entries.iter().any(|entry| entry == last) {
        return None;
    }
    let full_path = format!("{}/{last}", folder.path);
    let ignored = along(path.parent().unwrap_or(Path::new("")), folder);
    with_ignored(engine, ignored, || mount_file(engine, &full_path, last, Some(name), parent, mount, parent_index, Some(folder)))
}

/// A node of a nested project's tree (`$path`s relative to `base`, the folder of `project_file`) mounted as the child `name` of
/// `parent`, its `$properties` and `$attributes` given to it ([`apply_node_values`]), then its child nodes. A `$className` beside a
/// `$path` gives the class when the `$path` makes a Folder, as Rojo's snapshot_project_node does (a project file's `$path` to an
/// empty folder with `"$className": "Configuration"` is a Configuration; with another class Rojo refuses the build, and the
/// `$path`'s class is kept, reported). None when its `$path` is refused or names nothing, reported unless Rojo allows that
/// (`{ "optional": ... }`).
#[allow(clippy::too_many_arguments)]
fn mount_project_node(
    engine: &Engine,
    base: &ScanNode,
    project_file: &str,
    tree: &serde_json::Map<String, serde_json::Value>,
    parent: InstanceId,
    name: &str,
    mount: &mut MountCounts,
    relative: &str,
    mut parent_index: Option<&mut ChildIndex>,
) -> Option<InstanceId> {
    let reflection = &engine.reflection;
    let class_name = tree.get("$className").and_then(|value| value.as_str()).filter(|class_name| reflection.class_id(class_name).is_some_and(|class| !reflection.class(class).service));
    let optional = tree.get("$path").and_then(|value| value.get("optional")?.as_str());
    // (what was below the node's instance before its `$path` mounted, when it has child nodes: the rest its `$path` made, whose
    // names are other instances than the child nodes', as `rojo build` 7.6.1 makes them)
    let has_child_nodes = tree.iter().any(|(key, value)| !key.starts_with('$') && value.is_object());
    let before: Option<FxHashSet<InstanceId>> = (has_child_nodes && tree.contains_key("$path")).then(|| {
        let state = engine.state.borrow();
        find_child(&state, parent, name).map(|existing| state.dom.children_of(existing).iter().copied().collect()).unwrap_or_default()
    });
    let instance = match optional.or_else(|| tree.get("$path")?.as_str()) {
        Some(path) => {
            let segments: Vec<&str> = path.split(['/', '\\']).filter(|segment| !segment.is_empty() && *segment != ".").collect();
            if leaves_project_folder(path, &segments) {
                engine.warn(format!("{project_file}: $path {path} leaves the project's folder; not mounted"));
                return None;
            }
            let found = mount_listed_path(engine, base, path, &segments, parent, name, mount, relative, parent_index.as_deref_mut());
            if found.is_none() && optional.is_none() {
                engine.warn(format!("{project_file}: $path {path} names nothing ree can mount; not mounted"));
            }
            match (found, class_name) {
                (Some(found), class_name) => {
                    if let Some(class_name) = class_name
                        && let Err(made) = take_node_class(engine, found, class_name)
                    {
                        engine.warn(class_refused(project_file, name, class_name, path, &made));
                    }
                    found
                }
                // (an optional `$path` that is missing leaves a node with a `$className` that instance, its values and children, as
                // `rojo build` 7.6.1 makes it; one without is left out with its children)
                (None, Some(class_name)) if optional.is_some() => ensure_child_indexed(&mut engine.state.borrow_mut(), reflection, parent, name, class_name, mount, parent_index),
                (None, _) => return None,
            }
        }
        None => ensure_child_indexed(&mut engine.state.borrow_mut(), reflection, parent, name, class_name.unwrap_or("Folder"), mount, parent_index),
    };
    if let Some(id) = tree.get("$id").and_then(serde_json::Value::as_str) {
        note_rojo_id(&mut engine.state.borrow_mut(), instance, id);
    }
    // (checked when the project was read: nested_project, mount_project_file)
    if let Ok(Some(values)) = json_model::NodeValues::new(tree.get("$properties"), tree.get("$attributes"), relative, project_file) {
        apply_node_values(engine, instance, &values);
    }
    let made: FxHashSet<Box<[u8]>> = match before {
        Some(before) => {
            let state = engine.state.borrow();
            state.dom.children_of(instance).iter().filter(|child| !before.contains(child)).map(|&child| Box::from(state.dom.at(child).name.as_bytes())).collect()
        }
        None => FxHashSet::default(),
    };
    for (child_name, child) in tree {
        if let (false, Some(child)) = (child_name.starts_with('$'), child.as_object()) {
            let beside = made.contains(child_name.as_bytes());
            let mounted_as = if beside { beside_name(child_name) } else { child_name.clone() };
            let made = mount_project_node(engine, base, project_file, child, instance, &mounted_as, mount, &format!("{relative}/{child_name}"), None);
            if let (true, Some(made)) = (beside, made) {
                rename(engine, made, child_name);
            }
        }
    }
    Some(instance)
}

/// Gives `found`, what a Rojo project node's `$path` made, the node's `$className`, as Rojo's snapshot_project_node takes the pair:
/// a Folder becomes an instance of that class; anything else keeps its class, which Err names (Rojo refuses the build, the same
/// class too). A class ree doesn't know, or a service's, gives nothing (a node of its own would be a Folder).
fn take_node_class(engine: &Engine, found: InstanceId, class_name: &str) -> Result<(), String> {
    let reflection = &engine.reflection;
    let Some(class) = reflection.class_id(class_name).filter(|&class| !reflection.class(class).service) else { return Ok(()) };
    let mut state = engine.state.borrow_mut();
    let made_class = state.dom.at(found).class;
    if Some(made_class) != reflection.k(KClass::Folder) {
        return Err(reflection.class(made_class).name.to_string());
    }
    state.dom.set_class(reflection, found, class);
    state.project.implicit_dirs.retain(|&dir| dir != found);
    Ok(())
}

/// What to say about a node `name` of `project_file` whose `$className` and `$path` Rojo refuses together ([`take_node_class`])
fn class_refused(project_file: &str, name: &str, class_name: &str, path: &str, made: &str) -> String {
    format!("{project_file}: {name} has \"$className\": \"{class_name}\" and a $path to {path}, which is a {made}: Rojo takes both only when the $path is a Folder (Rojo refuses the build); mounted as the {made}")
}

/// A scanned directory mounted as the child `name` of `parent` (its init script, else its `init.csv`, else its init.meta.json
/// className decide its class, as Rojo looks for them; a Folder otherwise), then its contents.
fn mount_plain_directory_as(
    engine: &Engine,
    node: &ScanNode,
    parent: InstanceId,
    name: &str,
    mount: &mut MountCounts,
    relative: &mut String,
    parent_index: Option<&mut ChildIndex>,
) -> InstanceId {
    let reflection = &engine.reflection;
    let full_path = &node.path;
    if node.unlisted {
        engine.warn(format!("{full_path}: a Git repository's own directory; mounted as an empty Folder (Rojo builds what is in it)"));
    }
    let mut meta_entry: Option<&str> = None;
    let mut csv_entry: Option<&str> = None;
    // (priority in INIT_SCRIPTS, entry index, kind)
    let mut best_init: Option<(usize, usize, ScriptKind)> = None;
    if node.has_init {
        for (index, entry) in node.entries.iter().enumerate() {
            if !starts_with_ignore_ascii_case(entry, "init.") {
                continue;
            }
            if opens_as(entry, "init.meta.json") {
                meta_entry = Some(entry.as_str());
                continue;
            }
            if opens_as(entry, "init.csv") {
                csv_entry = Some(entry.as_str());
                continue;
            }
            if let Some(priority) = INIT_SCRIPTS.iter().position(|(name, _)| opens_as(entry, name)) {
                if best_init.is_none_or(|(best_p, _, _)| priority < best_p) {
                    best_init = Some((priority, index, INIT_SCRIPTS[priority].1));
                }
            }
        }
    }
    let meta_file = meta_entry.map(|file| format!("{full_path}/{file}"));
    let meta = meta_file.as_deref().and_then(|file| read_meta(engine, file, true));
    // (a class the engine's reflection does not have: `rojo build` 7.6.1 builds an instance of that class name, which ree
    // cannot make; a service's class, such as Workspace, both make, as a child like any other)
    let meta_class = meta.as_ref().and_then(LoadedMeta::class_name).and_then(|class_name| {
        let id = resolve_mount_class(reflection, class_name);
        if id.is_none() {
            engine.warn(format!("{}: className {class_name} is no class ree knows (Rojo builds an instance of that class name); mounted as a Folder", meta_file.as_deref().unwrap_or_default()));
        }
        id.map(|id| (class_name, id))
    });
    let init = best_init.map(|(_, index, kind)| {
        let found = &node.entries[index];
        let (class, run_context) = kind.class(mount.emit_legacy_scripts);
        (format!("{full_path}/{found}"), class, run_context)
    });
    // (Rojo looks for init.csv after the init scripts)
    let table = csv_entry.filter(|_| init.is_none()).and_then(|file| localization_contents(engine, &format!("{full_path}/{file}"), mount));
    // (Rojo applies the className first: refused there, the meta file's values are not applied either)
    let made_by_file = init.is_some() || table.is_some();
    let class_refused = meta_class.is_some() && made_by_file;
    if let (Some((meta_class_name, _)), Some(file), true) = (meta_class, &meta_file, class_refused) {
        let kind = if init.is_some() { "script" } else { "LocalizationTable" };
        engine.warn(format!("{file}: className in init.meta.json can only be specified if the affected directory would turn into a Folder instance (Rojo refuses the build); the directory is its init file's {kind}, not a {meta_class_name}"));
    }
    let known = match relative.as_str() {
        "StarterPlayer/StarterPlayerScripts" => Some("StarterPlayerScripts"),
        "StarterPlayer/StarterCharacterScripts" => Some("StarterCharacterScripts"),
        "Workspace/Terrain" => Some("Terrain"),
        _ => None,
    };
    let explicit_class = init
        .as_ref()
        .and_then(|&(_, c, _)| reflection.k(c))
        .or_else(|| table.as_ref().and_then(|_| reflection.class_id("LocalizationTable")))
        .or_else(|| meta_class.map(|(_, id)| id))
        .or_else(|| known.and_then(|name| reflection.class_id(name)));
    let implicit = explicit_class.is_none();
    let class_id = explicit_class.or_else(|| reflection.k(KClass::Folder)).expect("mounted class");
    let child = {
        let mut state = engine.state.borrow_mut();
        let child = ensure_child_class_indexed(&mut state, reflection, parent, name, class_id, mount, parent_index);
        if let Some((path, _, run_context)) = &init {
            let instance = state.dom.at_mut(child);
            instance.set_source_path(Some(Rc::from(path.as_str())));
            instance.set_source(None);
            mount.scripts += 1;
            if let Some(run_context) = *run_context {
                set_run_context(&mut state, reflection, mount, child, run_context);
            }
        }
        if let Some(contents) = table {
            set_localization_contents(&mut state, reflection, child, contents);
        }
        // (a directory that says no class of its own takes the place's, once its hierarchy is known: use_studio_hierarchy)
        if implicit {
            state.project.implicit_dirs.push(child);
        }
        child
    };
    // Rojo makes an init script or init.csv as the file it is, named by the directory, so the meta file beside such a file
    // is `<directory>.meta.json` inside the directory (its own name, whatever a project node calls it); then init.meta.json
    // (`rojo build` 7.6.1: `d/init.luau` with `d/d.meta.json`)
    if made_by_file {
        let own_name = full_path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(name);
        if let Some(adjacent) = adjacent_meta_file(Some(node), full_path, own_name) {
            if let Some(adjacent_meta) = read_meta(engine, &adjacent, false) {
                apply_meta(engine, child, adjacent_meta, &adjacent);
            }
        }
    }
    if let (Some(meta), Some(file), false) = (meta, &meta_file, class_refused) {
        apply_meta(engine, child, meta, file);
    }
    mount_directory_buf(engine, node, child, mount, relative);
    child
}

/// The meta file Rojo reads for the instance a file entry makes: `<name>.meta.json` in the file's `directory` (`name`: the
/// instance name the file's rule gives, before a project node renames it; `.server.luau` is "" and reads `.meta.json`), opened
/// by path as Rojo opens it, so the file system's case rule decides (`up.meta.json` for `Up.luau` on NTFS). `folder`: the
/// directory's listing, when the caller has it. None when there is none.
fn adjacent_meta_file(folder: Option<&ScanNode>, directory: &str, name: &str) -> Option<String> {
    if folder.is_some_and(|folder| !folder.meta_files) {
        return None;
    }
    let wanted = format!("{name}.meta.json");
    match folder {
        Some(folder) => folder.entries.iter().find(|entry| opens_as(entry, &wanted) && !folder.dirs.contains_key(*entry)).map(|entry| format!("{directory}/{entry}")),
        None => {
            let path = format!("{directory}/{wanted}");
            Path::new(&path).is_file().then_some(path)
        }
    }
}

/// A valid parsed `.meta.json` file kept across mounts (`ree run --batch`, `ree serve`, [`TemplateFiles`]),
/// caching its compiled `(ModelPlan, plan::Given)` per target class name so repeated mounts skip disk I/O,
/// JSON parsing, `rbx_binary` roundtrips, and `ModelPlan` construction. Malformed or erroring meta files are
/// never cached as plans, so their warnings still fire on every run.
struct CachedMeta {
    class_name: Option<String>,
    id: Option<String>,
    empty: bool,
    directory: bool,
    /// Raw file bytes kept only when `!empty`, for building plans on first target class or reporting errors
    bytes: Option<std::sync::Arc<[u8]>>,
    /// Compiled `(target_class_name, plan, given)` for successful applications
    plans: std::sync::Mutex<Vec<(String, std::sync::Arc<ModelPlan>, plan::Given)>>,
}

impl CachedMeta {
    fn parse(bytes: Vec<u8>, directory: bool) -> Result<(CachedMeta, json_model::Meta), String> {
        let meta = json_model::Meta::read(&bytes, directory)?;
        let empty = meta.is_empty();
        let cached = CachedMeta {
            class_name: meta.class_name.clone(),
            id: meta.id.clone(),
            empty,
            directory,
            bytes: (!empty).then(|| std::sync::Arc::from(bytes.into_boxed_slice())),
            plans: std::sync::Mutex::new(Vec::new()),
        };
        Ok((cached, meta))
    }

    fn clone_long_lived(&self) -> CachedMeta {
        CachedMeta {
            class_name: self.class_name.clone(),
            id: self.id.clone(),
            empty: self.empty,
            directory: self.directory,
            bytes: self.bytes.as_ref().map(|b| std::sync::Arc::from(&**b)),
            plans: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn cached_plan(&self, class_name: &str) -> Option<(std::sync::Arc<ModelPlan>, plan::Given)> {
        self.plans.lock().ok()?.iter().find(|(c, _, _)| c == class_name).map(|(_, p, g)| (p.clone(), *g))
    }

    fn store_plan(&self, class_name: &str, plan: &ModelPlan, given: plan::Given) {
        let plan = crate::alloc::long_lived(|| std::sync::Arc::new(ModelPlan::clone_compacted(plan)));
        if let Ok(mut plans) = self.plans.lock() {
            if !plans.iter().any(|(c, _, _)| c == class_name) {
                crate::alloc::long_lived(|| plans.push((class_name.to_string(), plan, given)));
            }
        }
    }
}

enum LoadedMeta {
    Fresh(json_model::Meta),
    FreshCached(json_model::Meta, std::sync::Arc<CachedMeta>),
    Cached(std::sync::Arc<CachedMeta>),
}

impl LoadedMeta {
    fn class_name(&self) -> Option<&str> {
        match self {
            LoadedMeta::Fresh(meta) | LoadedMeta::FreshCached(meta, _) => meta.class_name.as_deref(),
            LoadedMeta::Cached(cached) => cached.class_name.as_deref(),
        }
    }
}

/// A meta file read as Rojo reads it (`directory`: an init.meta.json, which may name a class); None, reported, for one Rojo
/// refuses ("File contained malformed .meta.json data")
fn read_meta(engine: &Engine, path: &str, directory: bool) -> Option<LoadedMeta> {
    let warn_malformed = |problem: String| {
        let kind = if directory { "init.meta.json" } else { ".meta.json" };
        engine.warn(format!("{path}: File contained malformed {kind} data ({problem}; Rojo refuses the build); not applied"));
    };
    if let Some(files) = template_files() {
        return match files.meta(path, directory) {
            Ok(cached) => Some(LoadedMeta::Cached(cached)),
            Err(problem) => {
                warn_malformed(problem);
                None
            }
        };
    }
    let keep = crate::lua::modules::keeping_between_runs();
    let frozen = crate::lua::modules::is_batch_frozen();
    if keep {
        type Entry = (Option<crate::files::Stamp>, std::sync::Arc<CachedMeta>);
        type Cache = std::sync::RwLock<FxHashMap<(String, bool), Entry>>;
        static KEPT: std::sync::OnceLock<Cache> = std::sync::OnceLock::new();
        let cache = KEPT.get_or_init(|| crate::alloc::long_lived(Default::default));
        let file_path = Path::new(path);
        let key = (path.to_string(), directory);
        if frozen {
            crate::files::note(file_path);
            if let Some((_, cached)) = cache.read().ok().and_then(|map| map.get(&key).cloned()) {
                return Some(LoadedMeta::Cached(cached));
            }
            match std::fs::read(path).map_err(|error| error.to_string()).and_then(|bytes| CachedMeta::parse(bytes, directory)) {
                Ok((cached, meta)) => {
                    let stored = crate::alloc::long_lived(|| std::sync::Arc::new(cached.clone_long_lived()));
                    if let Ok(mut map) = cache.write() {
                        crate::alloc::long_lived(|| map.insert(key, (None, stored.clone())));
                    }
                    return Some(LoadedMeta::FreshCached(meta, stored));
                }
                Err(problem) => {
                    warn_malformed(problem);
                    return None;
                }
            }
        }
        let stamp = crate::files::stamp(file_path);
        crate::files::note_stamp(file_path, stamp);
        if let Some((known_stamp, cached)) = cache.read().ok().and_then(|map| map.get(&key).cloned()) {
            if known_stamp == stamp && stamp.is_some() {
                return Some(LoadedMeta::Cached(cached));
            }
        }
        match std::fs::read(path).map_err(|error| error.to_string()).and_then(|bytes| CachedMeta::parse(bytes, directory)) {
            Ok((cached, meta)) => {
                if let Some(stamp_before) = stamp
                    && crate::files::stamp(file_path) == Some(stamp_before)
                {
                    let stored = crate::alloc::long_lived(|| std::sync::Arc::new(cached.clone_long_lived()));
                    if let Ok(mut map) = cache.write() {
                        crate::alloc::long_lived(|| map.insert(key, (Some(stamp_before), stored.clone())));
                    }
                    return Some(LoadedMeta::FreshCached(meta, stored));
                }
                return Some(LoadedMeta::Fresh(meta));
            }
            Err(problem) => {
                if let Ok(mut map) = cache.write() {
                    map.remove(&key);
                }
                warn_malformed(problem);
                return None;
            }
        }
    }
    crate::files::note(Path::new(path));
    match std::fs::read(path).map_err(|error| error.to_string()).and_then(|bytes| json_model::Meta::read(&bytes, directory)) {
        Ok(meta) => Some(LoadedMeta::Fresh(meta)),
        Err(problem) => {
            warn_malformed(problem);
            None
        }
    }
}

/// Gives `target`, the instance a file or directory made, the properties and attributes of its meta file `path` (Rojo's
/// AdjacentMetadata / DirectoryMetadata apply_properties: resolved by the target's class, as `rojo build` 7.6.1 writes them).
/// One Rojo refuses ("error applying meta file", an attribute it can't resolve) is reported and not applied.
fn apply_meta(engine: &Engine, target: InstanceId, loaded: LoadedMeta, path: &str) {
    let (meta, cache_slot) = match loaded {
        LoadedMeta::Fresh(meta) => (meta, None),
        LoadedMeta::FreshCached(meta, cached) => (meta, Some(cached)),
        LoadedMeta::Cached(cached) => {
            if let Some(id) = &cached.id {
                note_rojo_id(&mut engine.state.borrow_mut(), target, id);
            }
            if cached.empty {
                return;
            }
            let (class_name, name) = {
                let state = engine.state.borrow();
                let instance = state.dom.at(target);
                (engine.reflection.class(instance.class).name.to_string(), String::from_utf8_lossy(instance.name.as_bytes()).into_owned())
            };
            if let Some((plan, given)) = cached.cached_plan(&class_name) {
                merge_plan(engine, target, &plan, given);
                return;
            }
            let Some(bytes) = cached.bytes.as_deref() else { return };
            let Ok(meta) = json_model::Meta::read(bytes, cached.directory) else { return };
            let problem = match meta.model(&class_name, &name) {
                Ok(dom) => {
                    let (plan, given) = plan_of_values(engine, &dom);
                    cached.store_plan(&class_name, &plan, given);
                    merge_plan(engine, target, &plan, given);
                    return;
                }
                Err(json_model::MetaError::Property(problem)) => format!("error applying meta file ({problem}; Rojo refuses the build)"),
                Err(json_model::MetaError::Attribute(problem)) => format!("{problem} (Rojo refuses the build)"),
                Err(json_model::MetaError::Write(problem)) => written_where(engine, target, &name, problem),
            };
            engine.warn(format!("{path}: {problem}; not applied"));
            return;
        }
    };
    if let Some(id) = &meta.id {
        note_rojo_id(&mut engine.state.borrow_mut(), target, id);
    }
    if meta.is_empty() {
        return;
    }
    let (class_name, name) = {
        let state = engine.state.borrow();
        let instance = state.dom.at(target);
        (engine.reflection.class(instance.class).name.to_string(), String::from_utf8_lossy(instance.name.as_bytes()).into_owned())
    };
    let problem = match meta.model(&class_name, &name) {
        Ok(dom) => {
            let (plan, given) = plan_of_values(engine, &dom);
            if let Some(cached) = cache_slot {
                cached.store_plan(&class_name, &plan, given);
            }
            merge_plan(engine, target, &plan, given);
            return;
        }
        Err(json_model::MetaError::Property(problem)) => format!("error applying meta file ({problem}; Rojo refuses the build)"),
        Err(json_model::MetaError::Attribute(problem)) => format!("{problem} (Rojo refuses the build)"),
        Err(json_model::MetaError::Write(problem)) => written_where(engine, target, &name, problem),
    };
    engine.warn(format!("{path}: {problem}; not applied"));
}

/// rbx_binary's `problem` writing a lone instance named `name` (json_model's written), naming `target`, the instance it stands
/// for, by its full name, as `rojo build` 7.7.0 names it ("on instance ReplicatedStorage.Part", not "DataModel.Part")
fn written_where(engine: &Engine, target: InstanceId, name: &str, problem: String) -> String {
    let full_name = engine.state.borrow().dom.full_name(&engine.reflection, target);
    problem.replace(&format!("DataModel.{name}"), &full_name)
}

fn plan_of_values(engine: &Engine, dom: &WeakDom) -> (ModelPlan, plan::Given) {
    let plan = ModelPlan::new(&engine.reflection, dom, dom.root().children());
    // (an empty Tags or Attributes given replaces what the instance had: `rojo build` 7.6.1 writes them over a meta file's)
    let given = dom.root().children().first().and_then(|&root| dom.get_by_ref(root)).map_or(plan::Given::default(), |root| plan::Given {
        attributes: root.properties.contains_key(&rbx_dom_weak::ustr("Attributes")),
        tags: root.properties.contains_key(&rbx_dom_weak::ustr("Tags")),
    });
    (plan, given)
}

fn merge_plan(engine: &Engine, target: InstanceId, plan: &ModelPlan, given: plan::Given) {
    let mut state = engine.state.borrow_mut();
    plan.merge_root_into(&mut state, &engine.reflection, target, given);
    // (a Source given so is the module's, over the file it came from: a JSON module that has one is a script)
    let instance = state.dom.at_mut(target);
    if instance.source().is_some() {
        instance.set_flag(flags::JSON_MODULE, false);
    }
}

/// Gives `target` the values of the one instance `dom`'s root holds (a meta file's or a project node's, as `rojo build` writes
/// them): each property over the target's own, its attributes and tags, when it has some, in place of the target's
fn merge_values(engine: &Engine, target: InstanceId, dom: &WeakDom) {
    let (plan, given) = plan_of_values(engine, dom);
    merge_plan(engine, target, &plan, given);
}

/// Gives `target`, the instance a Rojo project node made, the node's `$properties` and `$attributes`, as `rojo build` 7.6.1
/// writes them (snapshot_project_node): resolved by the instance's class (its `$path`'s, else its `$className`, else the
/// service's or the place's own), each property over what the `$path` made (its meta files' values too), and `$attributes`
/// in place of every attribute it had. `Name` and `Parent` are left out, reported as Rojo warns of them; values Rojo refuses
/// are reported and none of the node's are applied.
fn apply_node_values(engine: &Engine, target: InstanceId, values: &json_model::NodeValues) {
    let (class_name, name) = {
        let state = engine.state.borrow();
        let instance = state.dom.at(target);
        (engine.reflection.class(instance.class).name.to_string(), String::from_utf8_lossy(instance.name.as_bytes()).into_owned())
    };
    let file = &values.file;
    let problem = match values.model(&class_name, &name) {
        Ok((dom, left_out)) => {
            for property in left_out {
                engine.warn(format!("Property '{property}' cannot be set manually, ignoring. Attempted to set in '{name}' at {file}"));
            }
            return merge_values(engine, target, &dom);
        }
        Err(json_model::MetaError::Property(problem)) => format!("Unresolvable property in project at path {file} ({problem}; Rojo refuses the build)"),
        Err(json_model::MetaError::Attribute(problem)) => format!("Unresolvable attribute in project at path {file} ({problem}; Rojo refuses the build)"),
        Err(json_model::MetaError::Write(problem)) => format!("{file}: {} (Rojo refuses the build)", written_where(engine, target, &name, problem)),
    };
    engine.warn(format!("{problem}; the $properties and $attributes of {name} not applied"));
}

/// The name Rojo gives the instance of a file a rule without a suffix of its own takes (`.txt`, `.rbxm`, `.rbxmx`): the file's
/// stem, its name up to the last dot (`a.b.txt` is "a.b"); a name with no dot but a leading one is all stem (`.txt` is ".txt").
fn file_stem(file_name: &str) -> &str {
    match file_name.rfind('.') {
        Some(0) | None => file_name,
        Some(dot) => &file_name[..dot],
    }
}

/// A file entry of a mounted directory (`file_name` its name on disk; `name` overrides the instance name; `folder`: the listing
/// holding it, when the caller has it) by Rojo's sync rules, each taking its suffix in lower case alone: scripts by suffix,
/// project files, JSON models, JSON modules, localization tables, text files, models, TOML and YAML modules, then the meta file
/// beside it ([`adjacent_meta_file`]). Other files are ignored. The instance it mounted (a model file's top instance named
/// `name`), if any.
#[allow(clippy::too_many_arguments)]
fn mount_file(
    engine: &Engine,
    full_path: &str,
    file_name: &str,
    name: Option<&str>,
    instance: InstanceId,
    mount: &mut MountCounts,
    parent_index: Option<&mut ChildIndex>,
    folder: Option<&ScanNode>,
) -> Option<InstanceId> {
    let made = mount_file_rule(engine, full_path, file_name, name, instance, mount, parent_index, folder)?;
    // (Rojo's rules for scripts, JSON modules, text files, localization tables, TOML and YAML each read the meta file beside
    // the file; project files and models read none)
    if let Some(rule_name) = made.1
        && folder.is_none_or(|folder| folder.meta_files)
        && let Some(separator) = full_path.rfind(['/', '\\'])
    {
        if let Some(meta_path) = adjacent_meta_file(folder, &full_path[..separator], rule_name) {
            if let Some(meta) = read_meta(engine, &meta_path, false) {
                apply_meta(engine, made.0, meta, &meta_path);
            }
        }
    }
    Some(made.0)
}

/// [`mount_file`]'s rules: the instance the file made, and the name its rule gave it when the rule reads a meta file
#[allow(clippy::too_many_arguments)]
fn mount_file_rule<'a>(
    engine: &Engine,
    full_path: &str,
    file_name: &'a str,
    name: Option<&str>,
    instance: InstanceId,
    mount: &mut MountCounts,
    parent_index: Option<&mut ChildIndex>,
    folder: Option<&ScanNode>,
) -> Option<(InstanceId, Option<&'a str>)> {
    let reflection = &engine.reflection;
    if let Some((script_name, kind)) = script_info(file_name) {
        let (script_class, run_context) = kind.class(mount.emit_legacy_scripts);
        let class_id = reflection.k(script_class).expect("mounted class");
        let mut state = engine.state.borrow_mut();
        let child = ensure_child_class_indexed(&mut state, reflection, instance, name.unwrap_or(script_name), class_id, mount, parent_index);
        let class = state.dom.at(child).class;
        if reflection.is_k(class, KClass::LuaSourceContainer) {
            let instance = state.dom.at_mut(child);
            instance.set_source_path(Some(Rc::from(full_path)));
            instance.set_source(None);
            // (a JSON module of an earlier root this script takes over is a script now)
            instance.set_flag(flags::JSON_MODULE, false);
            mount.scripts += 1;
        }
        // (`.plugin.luau`: a Script that runs in a plugin alone, which a playing client or server never starts: scripts.rs)
        if let Some(run_context) = run_context {
            set_run_context(&mut state, reflection, mount, child, run_context);
        }
        Some((child, Some(script_name)))
    } else if file_name.ends_with(".project.json") {
        // Rojo's project rule: a project file beside other files is its project's tree
        let listed_folder;
        let folder = match folder {
            Some(folder) => folder,
            None => {
                let Some((directory, _)) = full_path.rsplit_once('/') else { return None };
                listed_folder = listed(directory.to_string());
                keep_listing(engine, listed_folder.clone());
                &*listed_folder
            }
        };
        mount_project_file(engine, folder, full_path, file_name, name, instance, mount, parent_index).map(|made| (made, None))
    } else if file_name.ends_with(".txt") {
        // Rojo's text file: a StringValue named by the file's stem holding the file's text as it is (its line endings and a
        // byte order mark kept). Rojo refuses a file that is not UTF-8 (`rojo build` 7.6.1: "File was not valid UTF-8").
        let text = match read_mounted(full_path).map(String::from_utf8) {
            Ok(Ok(text)) => text,
            Ok(Err(_)) => {
                engine.warn(format!("{full_path}: a text file that is not UTF-8 (Rojo refuses it); not mounted"));
                mount.skipped += 1;
                return None;
            }
            Err(error) => {
                engine.warn(format!("{full_path}: {error}; not mounted"));
                mount.skipped += 1;
                return None;
            }
        };
        let mut state = engine.state.borrow_mut();
        let child = ensure_child_indexed(&mut state, reflection, instance, name.unwrap_or(file_stem(file_name)), "StringValue", mount, parent_index);
        if reflection.is_a(state.dom.at(child).class, "StringValue") {
            core::raw_set_silent(&mut state, reflection, child, K::Value as NameId, Value::String(Str::from(text.as_str())));
        }
        Some((child, Some(file_stem(file_name))))
    } else if file_name.ends_with(".model.json") {
        // Rojo's JSON model (project/json_model.rs): one instance, named after the file
        match mounted_plan(engine, full_path) {
            Some(plan) => {
                let made = instantiate_model(engine, &plan, name, instance);
                if let (Some(made), Some(id)) = (made, model_json_id(full_path)) {
                    note_rojo_id(&mut engine.state.borrow_mut(), made, &id);
                }
                made.map(|made| (made, None))
            }
            None => {
                mount.skipped += 1;
                None
            }
        }
    } else if file_name.ends_with(".json") && !file_name.ends_with(".meta.json") {
        // JSON modules (Rojo / JSON-backed data) return the decoded value; read on require
        let rule_name = &file_name[..file_name.len() - 5];
        let module_name = name.unwrap_or(rule_name);
        let class_id = reflection.k(KClass::ModuleScript).expect("mounted class");
        let mut state = engine.state.borrow_mut();
        let child = ensure_child_class_indexed(&mut state, reflection, instance, module_name, class_id, mount, parent_index);
        if reflection.is_k(state.dom.at(child).class, KClass::LuaSourceContainer) {
            let instance = state.dom.at_mut(child);
            instance.set_source_path(Some(Rc::from(full_path)));
            instance.set_source(None);
            instance.set_flag(flags::JSON_MODULE, true);
        }
        Some((child, Some(rule_name)))
    } else if file_name.ends_with(".csv") {
        // Rojo's localization table (localization_csv.rs), named by the file's stem
        let contents = localization_contents(engine, full_path, mount)?;
        let mut state = engine.state.borrow_mut();
        let child = ensure_child_indexed(&mut state, reflection, instance, name.unwrap_or(file_stem(file_name)), "LocalizationTable", mount, parent_index);
        set_localization_contents(&mut state, reflection, child, contents);
        Some((child, Some(file_stem(file_name))))
    } else if file_name.ends_with(".rbxm") || file_name.ends_with(".rbxmx") {
        // One top instance, named by the file's stem as Rojo names it. Rojo refuses the build for a model with none or more
        // (`rojo build` 7.6.1 and 7.7.0: "Rojo currently only supports model files with one top-level instance.").
        let plan = mounted_plan(engine, full_path)?;
        if plan.root_count() != 1 {
            engine.warn(format!("{full_path}: Rojo currently only supports model files with one top-level instance (this one has {}); not mounted", plan.root_count()));
            mount.skipped += 1;
            return None;
        }
        instantiate_model(engine, &plan, Some(name.unwrap_or(file_stem(file_name))), instance).map(|made| (made, None))
    } else if let Some(toml) = [(".toml", true), (".yaml", false), (".yml", false)].into_iter().find_map(|(suffix, toml)| file_name.ends_with(suffix).then_some(toml)) {
        // Rojo's TOML and YAML modules: a ModuleScript named by the file's stem whose source returns the file's data, the source
        // Rojo writes (data_files.rs); one Rojo refuses is reported and not mounted
        crate::lua::modules::note_read(engine, full_path);
        let source = read_mounted(full_path).map_err(|error| error.to_string()).and_then(|bytes| if toml { data_files::toml_module_source(&bytes) } else { data_files::yaml_module_source(&bytes) });
        let source = match source {
            Ok(source) => source,
            Err(problem) => {
                let problem = match (toml, data_files::is_too_deep(&problem)) {
                    (_, true) => problem,
                    (true, false) => format!("File contains malformed TOML ({problem}; Rojo refuses the build)"),
                    (false, false) if problem.contains("Rojo crashes") => problem,
                    (false, false) => format!("{problem} (Rojo refuses the build)"),
                };
                engine.warn(format!("{full_path}: {problem}; not mounted"));
                mount.skipped += 1;
                return None;
            }
        };
        let class_id = reflection.k(KClass::ModuleScript).expect("mounted class");
        let mut state = engine.state.borrow_mut();
        let child = ensure_child_class_indexed(&mut state, reflection, instance, name.unwrap_or(file_stem(file_name)), class_id, mount, parent_index);
        if reflection.is_k(state.dom.at(child).class, KClass::LuaSourceContainer) {
            let instance = state.dom.at_mut(child);
            instance.set_source_path(None);
            instance.set_source(Some(Rc::from(source.into_bytes())));
            instance.set_flag(flags::JSON_MODULE, false);
        }
        Some((child, Some(file_stem(file_name))))
    } else {
        None
    }
}

/// The Contents of the LocalizationTable a CSV file makes (localization_csv.rs), or None, reported, for one Rojo refuses or
/// that does not read
fn localization_contents(engine: &Engine, path: &str, mount: &mut MountCounts) -> Option<String> {
    let problem = match read_mounted(path) {
        Ok(bytes) => match localization_csv::contents(&bytes) {
            Ok(contents) => return Some(contents),
            Err(problem) => format!("not a valid LocalizationTable CSV file ({problem}; Rojo refuses the build)"),
        },
        Err(error) => error.to_string(),
    };
    engine.warn(format!("{path}: {problem}; not mounted"));
    mount.skipped += 1;
    None
}

/// Gives a mounted LocalizationTable its Contents (what its entries are read from: services/localization.rs)
fn set_localization_contents(state: &mut State, reflection: &Reflection, table: InstanceId, contents: String) {
    if let (true, Some(property)) = (reflection.is_a(state.dom.at(table).class, "LocalizationTable"), reflection.name_id("Contents")) {
        core::raw_set_silent(state, reflection, table, property, Value::String(Str::from(contents.as_str())));
    }
}

/// A project file beside other files (`*.project.json`; `folder`, the listing holding it) mounted as the child `name` of
/// `parent`: its project's tree, as Rojo's project rule builds it (`rojo build` 7.6.1 and 7.7.0): named by the project's
/// `name`, else by the file with its suffix stripped whole (`x.project.json` "x", `.project.json` ""), or by the project node
/// whose `$path` names it, its `$path`s relative to its folder. One that does not read is reported and not mounted (Rojo
/// refuses the build: "File was not a valid Rojo project").
#[allow(clippy::too_many_arguments)]
fn mount_project_file(
    engine: &Engine,
    folder: &ScanNode,
    path: &str,
    file_name: &str,
    name: Option<&str>,
    parent: InstanceId,
    mount: &mut MountCounts,
    parent_index: Option<&mut ChildIndex>,
) -> Option<InstanceId> {
    let Some(project) = read_json(path).filter(|project| project.get("tree").is_some_and(serde_json::Value::is_object)) else {
        engine.warn(format!("{path}: not a valid Rojo project (JSON with a \"tree\" object; Rojo refuses the build); not mounted"));
        mount.skipped += 1;
        return None;
    };
    let valid = match validate_project_cached(project, path) {
        Ok(valid) => valid,
        Err(problem) => {
            engine.warn(format!("{path}: not a valid Rojo project ({problem}; Rojo refuses the build); not mounted"));
            mount.skipped += 1;
            return None;
        }
    };
    let tree = valid.project.get("tree").and_then(serde_json::Value::as_object)?;
    let stem = &file_name[..file_name.len() - ".project.json".len()];
    let name = name.or_else(|| valid.project.get("name")?.as_str()).unwrap_or(stem);
    let stopped = if mount.project_depth > MAX_PROJECT_NESTING {
        Some(format!("project nesting too deep (past {MAX_PROJECT_NESTING} levels)"))
    } else if mount.projects >= MAX_PROJECTS_PER_MOUNT {
        Some(format!("more than {MAX_PROJECTS_PER_MOUNT} projects in one mount"))
    } else {
        None
    };
    if let Some(reason) = stopped {
        engine.warn(format!("{path}: {reason}; not mounted"));
        mount.skipped += 1;
        return None;
    }
    mount.projects += 1;
    mount.project_depth += 1;
    let instance = with_project_globs(engine, &valid.globs, &folder.path, || with_legacy_scripts(mount, valid.emit, |mount| mount_project_node(engine, folder, path, tree, parent, name, mount, "", parent_index)));
    mount.project_depth -= 1;
    instance
}

/// A mounted model file's instances made under `parent`; with `name` (Rojo: a model file is one instance, named by its file or
/// its project node) a single top instance takes that name. Each is a child of its own (never merged into one of its name).
fn instantiate_model(engine: &Engine, plan: &ModelPlan, name: Option<&str>, parent: InstanceId) -> Option<InstanceId> {
    let created = plan.instantiate(engine, Some(parent));
    if let (Some(name), [root]) = (name, created.as_slice()) {
        let mut state = engine.state.borrow_mut();
        core::raw_set_silent(&mut state, &engine.reflection, *root, K::Name as NameId, Value::String(Str::from(name)));
    }
    let state = engine.state.borrow();
    match name {
        Some(name) => created.iter().copied().find(|root| state.dom.at(*root).name.as_bytes() == name.as_bytes()),
        None => created.first().copied(),
    }
}

/// A model file's instances: a Studio model (.rbxm / .rbxmx), or Rojo's JSON model (.model.json),
/// whose top instance is named after the file (one that does not decode, or one Rojo would reject, is reported here),
/// and whether reading it noted anything (also reported here: [`decode_model`]). Their rotations are as a client
/// receives them (received.rs). None when it does not decode or holds nothing.
fn decode_model_file(engine: &Engine, path: &str, bytes: &[u8]) -> Option<(WeakDom, bool)> {
    let file_name = Path::new(path).file_name()?.to_string_lossy();
    let mut noted = false;
    let mut dom = if !file_name.ends_with(".model.json") {
        match decode_model(bytes) {
            Ok((dom, notes)) => {
                noted = !notes.is_empty();
                warn_notes(engine, path, &notes);
                dom
            }
            Err(message) => {
                engine.warn(format!("{path}: {message}; not mounted"));
                return None;
            }
        }
    } else {
        // (the top instance's `id`, for Rojo's Ref attributes: parsed in the same pass and kept by path)
        match json_model::decode_with_id(bytes, &file_name[..file_name.len() - ".model.json".len()]) {
            Ok(Some((dom, id))) => {
                if let Ok(mut ids) = model_json_ids().lock() {
                    match id {
                        Some(id) => crate::alloc::long_lived(|| ids.insert(path.to_string(), id)),
                        None => ids.remove(path),
                    };
                }
                dom
            }
            Ok(None) => {
                if let Ok(mut ids) = model_json_ids().lock() {
                    ids.remove(path);
                }
                return None;
            }
            Err(message) => {
                if let Ok(mut ids) = model_json_ids().lock() {
                    ids.remove(path);
                }
                engine.warn(format!("{path}: {message}; not mounted"));
                return None;
            }
        }
    };
    received::as_received(&mut dom);
    Some((dom, noted))
}

/// The `id` of each `.model.json` read whose top instance gives one, by path, as the file read last ([`decode_model_file`])
fn model_json_ids() -> &'static std::sync::Mutex<FxHashMap<String, String>> {
    static IDS: std::sync::OnceLock<std::sync::Mutex<FxHashMap<String, String>>> = std::sync::OnceLock::new();
    IDS.get_or_init(|| crate::alloc::long_lived(Default::default))
}

/// The `id` the `.model.json` at `path` gives its top instance
fn model_json_id(path: &str) -> Option<String> {
    model_json_ids().lock().ok()?.get(path).cloned()
}

/// Notes `rojo_id` as the id of `instance`, which Rojo's Ref attributes name ([`resolve_rojo_refs`])
pub(crate) fn note_rojo_id(state: &mut State, instance: InstanceId, rojo_id: &str) {
    state.project.rojo_ids.push((instance, Box::from(rojo_id)));
}

/// Notes `instance`, made holding a `Rojo_Id` or `Rojo_Target_*` attribute ([`resolve_rojo_refs`])
pub(crate) fn note_rojo_ref(state: &mut State, instance: InstanceId) {
    state.project.rojo_refs.push(instance);
}

/// Rojo's Ref attributes, as `rojo build` 7.6.1 resolves them once a project's tree is built (kit
/// parity-backlog/probe/rojo-properties, group refs): an instance's id is its node's `$id`, its meta file's `id` or its .model.json's
/// top `id`, unless it has a string `Rojo_Id` attribute, which wins; each `Rojo_Target_<Property>` attribute naming the id of one
/// instance sets that Ref property to it. An id no instance or two have sets nothing, nor does a property the class lacks or
/// `Name`; a value that is no string is reported as Rojo warns of it; a property that is no Ref is reported in rbx_binary's words,
/// as Rojo refuses the build. The attributes stay. Nothing to do (the usual case) costs a check of two empty lists.
pub fn resolve_rojo_refs(engine: &Engine) {
    let (ids, holders) = {
        let mut state = engine.state.borrow_mut();
        if state.project.rojo_refs.is_empty() {
            state.project.rojo_ids.clear();
            return;
        }
        (std::mem::take(&mut state.project.rojo_ids), std::mem::take(&mut state.project.rojo_refs))
    };
    let reflection = &engine.reflection;
    let mut warnings = Vec::new();
    {
        let mut state = engine.state.borrow_mut();
        let alive = |state: &State, id: InstanceId| state.dom.get(id).is_some();
        // (each instance's id: the last noted, then its Rojo_Id attribute)
        let mut id_of: FxHashMap<InstanceId, Box<str>> = FxHashMap::default();
        for (instance, id) in ids {
            id_of.insert(instance, id);
        }
        for &holder in &holders {
            if !alive(&state, holder) {
                continue;
            }
            if let Some(Value::String(id)) = state.dom.at(holder).cold().attributes.get(b"Rojo_Id") {
                id_of.insert(holder, Box::from(id.to_str_lossy().as_ref()));
            }
        }
        // (an id two instances have names neither)
        let mut by_id: FxHashMap<Box<str>, Option<InstanceId>> = FxHashMap::default();
        for (instance, id) in id_of {
            if alive(&state, instance) {
                by_id.entry(id).and_modify(|found| *found = None).or_insert(Some(instance));
            }
        }
        let mut seen = FxHashSet::default();
        for holder in holders {
            if !seen.insert(holder) || !alive(&state, holder) {
                continue;
            }
            let targets: Vec<(String, Value)> = state.dom.at(holder).cold().attributes.iter().filter_map(|(name, value)| {
                let name = name.to_str_lossy();
                name.starts_with("Rojo_Target_").then(|| (name.into_owned(), value.clone()))
            }).collect();
            for (attribute, value) in targets {
                let property = &attribute["Rojo_Target_".len()..];
                let Value::String(id) = &value else {
                    let kind = crate::record::attribute_variant(engine, &value).map_or_else(|| "another type".to_string(), |variant| format!("{:?}", variant.ty()));
                    warnings.push(format!("Attribute {attribute} is of type {kind} when it was expected to be a String"));
                    continue;
                };
                let Some(&Some(target)) = by_id.get(id.to_str_lossy().as_ref()) else { continue };
                let class = state.dom.at(holder).class;
                let Some(info) = reflection.name_id(property).and_then(|name| reflection.class_property(class, name)) else { continue };
                if property == "Name" {
                    continue;
                }
                if info.instance_type.is_none() {
                    let name = String::from_utf8_lossy(state.dom.at(holder).name.as_bytes()).into_owned();
                    if let Some(problem) = json_model::ref_refused(&reflection.class(class).name, &name, property) {
                        let full_name = state.dom.full_name(reflection, holder);
                        warnings.push(format!("{} (Rojo refuses the build); {attribute} not applied", problem.replace(&format!("DataModel.{name}"), &full_name)));
                    }
                    continue;
                }
                if info.instance_class.is_some_and(|wanted| !reflection.class(state.dom.at(target).class).is_a(wanted)) {
                    continue;
                }
                core::raw_set_silent(&mut state, reflection, holder, info.name, Value::Instance(target));
            }
        }
    }
    for warning in warnings {
        engine.warn(warning);
    }
}

/// A model file's load notes ([`decode_model`]) as warnings that name the file.
pub(crate) fn warn_notes(engine: &Engine, path: &str, notes: &[String]) {
    for note in notes {
        engine.warn(format!("{path}: {note}"));
    }
}

/// A mounted model file converted: read, decoded and converted, or, in a process that keeps compiled
/// modules (a service), the plan kept for the file while its size and modification time are unchanged
/// (a sim mounts the same bundle file run after run; one whose reading noted something is read again, so each run
/// reports it). None when it does not read or decode.
fn mounted_plan(engine: &Engine, path: &str) -> Option<std::sync::Arc<ModelPlan>> {
    type Entry = (crate::files::Stamp, std::sync::Arc<ModelPlan>);
    type Kept = std::sync::Mutex<FxHashMap<String, Entry>>;
    static KEPT: std::sync::OnceLock<Kept> = std::sync::OnceLock::new();
    let keep = crate::lua::modules::keeping_between_runs();
    let frozen = crate::lua::modules::is_batch_frozen();
    let file_path = Path::new(path);
    let known = if keep {
        let kept = KEPT.get_or_init(|| crate::alloc::long_lived(Kept::default));
        kept.lock().ok().and_then(|map| map.get(path).cloned())
    } else {
        None
    };
    if frozen {
        if let Some((kept_stamp, plan)) = known {
            crate::files::note_stamp(file_path, Some(kept_stamp));
            return Some(plan);
        }
    }
    let stamp = crate::files::stamp(file_path);
    crate::files::note_stamp(file_path, stamp);
    if let Some((kept_stamp, plan)) = known {
        if Some(kept_stamp) == stamp {
            return Some(plan);
        }
    }
    let bytes = std::fs::read(path).ok()?;
    let (dom, noted) = decode_model_file(engine, path, &bytes)?;
    let plan = std::sync::Arc::new(ModelPlan::new(&engine.reflection, &dom, dom.root().children()));
    if let (true, Some(stamp), false) = (keep, stamp, noted) {
        let kept = KEPT.get_or_init(|| crate::alloc::long_lived(Kept::default));
        let plan = crate::alloc::long_lived(|| std::sync::Arc::new(ModelPlan::clone_compacted(&plan)));
        if let Ok(mut map) = kept.lock() {
            if !frozen {
                map.retain(|other, (other_stamp, _)| crate::files::stamp(Path::new(other)) == Some(*other_stamp));
            }
            crate::alloc::long_lived(|| map.insert(path.to_string(), (stamp, plan.clone())));
        }
        return Some(plan);
    }
    Some(plan)
}

/// One explicit mount (`--mount Service/Name=<path>` / `--instance Service/Name=<ClassName>`,
/// cli/rojo.mjs translates Rojo project files into these): `segments` is the instance path below
/// the DataModel, starting with a service.
#[derive(Clone, Debug, PartialEq)]
pub struct Mount {
    pub segments: Vec<String>,
    pub target: MountTarget,
    /// What a Rojo project file's `globIgnorePaths` leave out of a directory ([`crate::rojo::Tree`])
    pub(crate) ignored: Vec<IgnoreRule>,
    /// The `emitLegacyScripts` of the Rojo project file that maps the path ([`crate::rojo::Tree`]; true for `--mount`): false makes
    /// `.server` / `.client` files Scripts with RunContext Server / Client ([`ScriptKind::class`])
    pub(crate) emit_legacy_scripts: bool,
    /// What the Rojo project tree node the mount stands for brings to it ([`crate::rojo::Tree`]; nothing for `--mount`)
    pub(crate) node: RojoNode,
}

/// What a Rojo project tree's node brings to its mount ([`Mount::node`])
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RojoNode {
    /// The `$properties` and `$attributes` of the nodes the mounted instance stands for, given to it in order once it is mounted
    /// ([`apply_node_values`]): a `$path`ed project file's root's, then the node's own
    pub values: Vec<std::sync::Arc<json_model::NodeValues>>,
    /// The node's `$className` beside its `$path`, which what the `$path` makes takes when it is a Folder ([`take_node_class`])
    pub class: Option<NodeClass>,
    /// The mount is a tree's: each middle segment is the last instance of its name, as a node's instance comes after what its
    /// parent's `$path` made (`rojo build` 7.6.1)
    pub in_tree: bool,
    /// The node's parent has a `$path`: an instance of the node's name that `$path` made is another than the node's own, which is
    /// made beside it ([`ProjectState::rojo_made`])
    pub beside_path: bool,
    /// The node has child nodes: the names its `$path` makes below its instance are kept for them
    pub has_child_nodes: bool,
    /// The node's `$id`, which Rojo's Ref attributes name ([`resolve_rojo_refs`])
    pub id: Option<String>,
}

/// A Rojo project node's `$className` beside its `$path`, and the project file that gives it ([`Mount::class`])
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NodeClass {
    pub class_name: String,
    pub file: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MountTarget {
    /// A directory (its contents become the instance's children, as a Rojo $path) or a file
    Path(String),
    /// An instance of this class (Rojo $className nodes without a $path)
    Class(String),
}

impl Mount {
    /// `Service/Name/...=<value>`; `class` for --instance.
    pub fn parse(text: &str, class: bool) -> Result<Mount, String> {
        let flag = if class { "--instance" } else { "--mount" };
        let (path, value) = text.split_once('=').ok_or_else(|| format!("{flag} needs Service/Name=<{}>", if class { "ClassName" } else { "path" }))?;
        let segments: Vec<String> = path.split(['/', '\\']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
        if segments.is_empty() || value.trim().is_empty() {
            return Err(format!("{flag} {text}: an instance path and a value are needed"));
        }
        let target = if class { MountTarget::Class(value.trim().to_string()) } else { MountTarget::Path(value.to_string()) };
        Ok(Mount { segments, target, ignored: Vec::new(), emit_legacy_scripts: true, node: RojoNode::default() })
    }
}

/// The class of a place's own instance that a project's tree names without one, by the class it is in: Rojo's rule (`rojo build` 7.6.1:
/// a node with neither `$className` nor `$path` is one of these, or a service, or refused)
pub(crate) fn place_class(parent_class: &str, name: &str) -> Option<&'static str> {
    match (parent_class, name) {
        ("StarterPlayer", "StarterPlayerScripts") => Some("StarterPlayerScripts"),
        ("StarterPlayer", "StarterCharacterScripts") => Some("StarterCharacterScripts"),
        ("Workspace", "Terrain") => Some("Terrain"),
        _ => None,
    }
}

/// Applies one [`Mount`]: the service, Folders for missing intermediate instances, then the
/// directory / file / class instance at the last segment. A directory mounted at a service
/// merges its contents into the service.
pub fn mount_at(engine: &Engine, spec: &Mount) -> Result<MountCounts, String> {
    mount_at_with_node(engine, spec, None)
}

fn mount_at_with_node(engine: &Engine, spec: &Mount, pre_node: Option<std::sync::Arc<ScanNode>>) -> Result<MountCounts, String> {
    let mut mount = MountCounts { emit_legacy_scripts: spec.emit_legacy_scripts, ..MountCounts::default() };
    let reflection = &engine.reflection;
    let service_name = &spec.segments[0];
    if !reflection.class_by_name(service_name).is_some_and(|c| c.service) {
        return Err(format!("{}: {service_name} is not a service (paths start with one, e.g. ReplicatedStorage/{})", spec.segments.join("/"), spec.segments.join("/")));
    }
    let game = engine.world().game;
    let service = services::get_service(engine, game, service_name).map_err(|_| format!("{service_name}: not a service"))?;
    let (last, middle) = spec.segments[1..].split_last().map_or((None, &[][..]), |(last, middle)| (Some(last), middle));
    let mut parent = service;
    for segment in middle {
        let mut state = engine.state.borrow_mut();
        // (a tree's node is the last instance of its name: what its parent's `$path` made comes before it)
        if let Some(node) = spec.node.in_tree.then(|| last_child(&state, parent, segment)).flatten() {
            parent = node;
            continue;
        }
        let class = place_class(&reflection.class(state.dom.at(parent).class).name, segment).unwrap_or("Folder");
        parent = ensure_child(&mut state, reflection, parent, segment, class, &mut mount);
    }
    let relative = spec.segments.join("/");
    // (a node beside an instance of its name that its parent's `$path` made is another instance: it mounts under a name of its own,
    // then takes its name, as `rojo build` 7.6.1 makes both)
    let beside = last.filter(|last| spec.node.beside_path && engine.state.borrow().project.rojo_made.get(&parent).is_some_and(|made| made.contains(last.as_bytes()))).map(|last| beside_name(last));
    let named = last;
    let last = beside.as_ref().or(last);
    // (what was below the node's instance before its `$path` mounted, when the node has child nodes: the rest its `$path` made)
    let before: Option<FxHashSet<InstanceId>> = (spec.node.has_child_nodes && matches!(spec.target, MountTarget::Path(_))).then(|| {
        let state = engine.state.borrow();
        let target = match last {
            Some(last) => find_child(&state, parent, last),
            None => Some(service),
        };
        target.map(|target| state.dom.children_of(target).iter().copied().collect()).unwrap_or_default()
    });
    // (the instance the mount stands for, which its project nodes' values go to)
    let mounted = match &spec.target {
        MountTarget::Class(class_name) => match last {
            None => Some(service),
            Some(last) => {
                let class = reflection.class_id(class_name).filter(|&c| !reflection.class(c).service);
                let class_name = if class.is_some() { class_name.as_str() } else { "Folder" };
                let mut state = engine.state.borrow_mut();
                Some(ensure_child(&mut state, reflection, parent, last, class_name, &mut mount))
            }
        },
        MountTarget::Path(path) => {
            let path = normalize(path).trim_end_matches('/').to_string();
            crate::files::note(Path::new(&path));
            let node = match pre_node {
                Some(node) if template_files().is_none() => Some(node),
                _ => {
                    let is_dir = match template_files() {
                        Some(files) => files.is_dir(&path),
                        None => std::fs::metadata(&path).map(|metadata| metadata.is_dir()),
                    };
                    if is_dir.map_err(|e| format!("{}={path}: {e}", spec.segments.join("/")))? {
                        Some(listed(path.clone()))
                    } else {
                        None
                    }
                }
            };
            if let Some(node) = node {
                engine.state.borrow_mut().dom.reserve(node.approx_instances);
                let ignored = (!spec.ignored.is_empty()).then(|| spec.ignored.iter().map(|rule| rule.clone().at(&node.path)).collect());
                let mounted = with_ignored(engine, ignored, || match last {
                    Some(last) => mount_directory_as(engine, &node, parent, last, &mut mount, &relative, None),
                    None => {
                        mount_directory(engine, &node, service, &mut mount, service_name);
                        service
                    }
                });
                keep_listing(engine, node);
                Some(mounted)
            } else {
                let Some(last) = last else {
                    return Err(format!("{service_name}={path}: a file cannot be mounted as a service"));
                };
                let file_name = Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                if ends_with_ignore_ascii_case(&file_name, ".rbx") {
                    // a Roblox archive mounted on its own, as a model file is (a Rojo tree holds none: Rojo does not
                    // read them, so mount_file leaves them out of directories)
                    mounted_plan(engine, &path).and_then(|plan| instantiate_model(engine, &plan, Some(last), parent))
                } else {
                    mount_file(engine, &path, &file_name, Some(last), parent, &mut mount, None, None)
                }
            }
        }
    };
    if let (Some(mounted), Some(_), Some(named)) = (mounted, &beside, named) {
        rename(engine, mounted, named);
    }
    if let (Some(mounted), Some(before)) = (mounted, before) {
        let mut state = engine.state.borrow_mut();
        let made: FxHashSet<Box<[u8]>> = state.dom.children_of(mounted).iter().filter(|child| !before.contains(child)).map(|&child| Box::from(state.dom.at(child).name.as_bytes())).collect();
        if !made.is_empty() {
            state.project.rojo_made.insert(mounted, made);
        }
    }
    if let (Some(mounted), Some(id)) = (mounted, &spec.node.id) {
        note_rojo_id(&mut engine.state.borrow_mut(), mounted, id);
    }
    if let (Some(mounted), Some(class), MountTarget::Path(path)) = (mounted, &spec.node.class, &spec.target)
        && let Err(made) = take_node_class(engine, mounted, &class.class_name)
    {
        engine.warn(class_refused(&class.file, named.map_or(service_name, |last| last), &class.class_name, path, &made));
    }
    if let Some(mounted) = mounted {
        for values in &spec.node.values {
            apply_node_values(engine, mounted, values);
        }
    }
    Ok(mount)
}

/// The contents of directory `path` mounted as the children of `instance`, as a mounted root's
/// directories are (scripts by suffix, `init` scripts making modules with children, Folders, JSON
/// modules, models): a record harness's own modules.
pub fn mount_children(engine: &Engine, path: &str, instance: InstanceId) -> MountCounts {
    let mut mount = MountCounts::default();
    let node = listed(normalize(path).trim_end_matches('/').to_string());
    engine.state.borrow_mut().dom.reserve(node.approx_instances);
    mount_directory(engine, &node, instance, &mut mount, "");
    keep_listing(engine, node);
    mount
}

/// Mounts `<Root>/<Service>/...` directories onto the matching services.
pub fn mount_layout_root(engine: &Engine, root: &str) -> MountCounts {
    mount_scanned_layout_root(engine, scan_layout_root(root, &engine.reflection))
}

/// Single-flight layout root cache used while `ree run --batch` keeps the filesystem frozen.
fn batch_layout_root(root: &str, reflection: &Reflection) -> Vec<(String, std::sync::Arc<ScanNode>)> {
    static BATCH_ROOTS: std::sync::OnceLock<ScanFlights<Vec<(String, std::sync::Arc<ScanNode>)>>> = std::sync::OnceLock::new();
    let flights = BATCH_ROOTS.get_or_init(|| crate::alloc::long_lived(ScanFlights::new));
    // (by the root and the reflection that tells which of its directories are services: [`Reflection::unique`])
    let key = format!("{}\u{0}{root}", reflection.unique());
    flights.run(&key, || scan_layout_root_uncached(root, reflection), |scanned| crate::alloc::long_lived(|| scanned.clone()))
}

/// Layout root `root`'s service directories, listed: what [`mount_layout_root`] mounts, in its order.
fn scan_layout_root(root: &str, reflection: &Reflection) -> Vec<(String, std::sync::Arc<ScanNode>)> {
    crate::files::note_listing(Path::new(root));
    if let Some(files) = template_files() {
        return files.layout_root(root, reflection);
    }
    if crate::lua::modules::is_batch_frozen() && rayon::current_thread_index().is_none() {
        return batch_layout_root(root, reflection);
    }
    scan_layout_root_uncached(root, reflection)
}

fn scan_layout_root_uncached(root: &str, reflection: &Reflection) -> Vec<(String, std::sync::Arc<ScanNode>)> {
    let mut services_found = Vec::new();
    if let Ok(read) = std::fs::read_dir(root) {
        for entry in read.flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            if name.starts_with('.') || !reflection.class_by_name(&name).is_some_and(|c| c.service) {
                continue;
            }
            let kind = entry.file_type().ok();
            let plain = kind.is_some_and(|k| !k.is_symlink()) && !name.ends_with(['.', ' ']);
            let is_dir = match kind {
                Some(k) if plain => k.is_dir(),
                _ => std::fs::metadata(format!("{root}/{name}")).is_ok_and(|m| m.is_dir()),
            };
            if is_dir {
                services_found.push(name);
            }
        }
    }
    // (in Rojo's order, as a DataModel tree's services are: a service the mount makes is the DataModel's next child)
    services_found.sort_unstable();
    if services_found.len() > 1 && !crate::lua::modules::is_batch_frozen() {
        use rayon::prelude::*;
        services_found.into_par_iter().map(|name| {
            let node = listed(format!("{root}/{name}"));
            (name, node)
        }).collect()
    } else {
        services_found.into_iter().map(|name| {
            let node = listed(format!("{root}/{name}"));
            (name, node)
        }).collect()
    }
}

fn is_common_service_name(name: &str) -> bool {
    matches!(
        name,
        "Workspace"
            | "ReplicatedStorage"
            | "ReplicatedFirst"
            | "ServerScriptService"
            | "ServerStorage"
            | "StarterGui"
            | "StarterPack"
            | "StarterPlayer"
            | "Lighting"
            | "SoundService"
            | "Players"
            | "Teams"
            | "Chat"
            | "TextChatService"
            | "LocalizationService"
            | "MaterialService"
            | "TestService"
            | "VoiceChatService"
            | "CoreGui"
            | "GuiService"
            | "HttpService"
            | "RunService"
            | "CollectionService"
            | "TweenService"
            | "UserInputService"
            | "TextService"
            | "InsertService"
            | "JointsService"
            | "Debris"
            | "ContextActionService"
            | "MarketplaceService"
            | "ProximityPromptService"
            | "PathfindingService"
            | "PhysicsService"
            | "PolicyService"
            | "SocialService"
            | "BadgeService"
            | "GroupService"
            | "MemoryStoreService"
            | "MessagingService"
            | "DataStoreService"
            | "TeleportService"
            | "AssetService"
            | "ContentProvider"
            | "AvatarEditorService"
            | "AnalyticsService"
            | "LogService"
            | "ScriptContext"
    )
}

enum EarlyEntry {
    Scanned(String, std::sync::Arc<ScanNode>),
    Deferred(String),
}

fn scan_layout_root_early(root: &str) -> Vec<EarlyEntry> {
    crate::files::note_listing(Path::new(root));
    let mut dirs: Vec<(String, bool)> = Vec::new();
    if let Ok(read) = std::fs::read_dir(root) {
        for entry in read.flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            if name.starts_with('.') {
                continue;
            }
            let kind = entry.file_type().ok();
            let plain = kind.is_some_and(|k| !k.is_symlink()) && !name.ends_with(['.', ' ']);
            let is_dir = match kind {
                Some(k) if plain => k.is_dir(),
                _ => std::fs::metadata(format!("{root}/{name}")).is_ok_and(|m| m.is_dir()),
            };
            if is_dir {
                let common = is_common_service_name(&name);
                dirs.push((name, common));
            }
        }
    }
    dirs.sort_unstable();
    let common_count = dirs.iter().filter(|(_, c)| *c).count();
    if common_count > 1 && !crate::lua::modules::is_batch_frozen() {
        use rayon::prelude::*;
        dirs.into_par_iter()
            .map(|(name, common)| {
                if common {
                    let node = listed(format!("{root}/{name}"));
                    EarlyEntry::Scanned(name, node)
                } else {
                    EarlyEntry::Deferred(name)
                }
            })
            .collect()
    } else {
        dirs.into_iter()
            .map(|(name, common)| {
                if common {
                    let node = listed(format!("{root}/{name}"));
                    EarlyEntry::Scanned(name, node)
                } else {
                    EarlyEntry::Deferred(name)
                }
            })
            .collect()
    }
}

fn mount_scanned_layout_root(engine: &Engine, scanned: Vec<(String, std::sync::Arc<ScanNode>)>) -> MountCounts {
    let approx: usize = scanned.iter().map(|(_, node)| node.approx_instances).sum();
    engine.state.borrow_mut().dom.reserve(approx);
    let mut mount = MountCounts::default();
    let game = engine.world().game;
    for (name, node) in scanned {
        let Ok(service) = services::get_service(engine, game, &name) else { continue };
        mount_directory(engine, &node, service, &mut mount, &name);
        keep_listing(engine, node);
    }
    mount
}

/// Layout roots listed on the thread pool while the caller goes on (the mount lists them during
/// Engine.Start, which needs no files): [`Prescan::mount`] mounts each as [`mount_layout_root`] would.
/// A pool of the caller's thread alone lists them when the caller waits ([`listing`]).
pub struct Prescan {
    roots: Vec<(String, crate::sort::channel::Receiver<Vec<(String, std::sync::Arc<ScanNode>)>>)>,
    early_roots: Vec<(String, crate::sort::channel::Receiver<Vec<EarlyEntry>>)>,
    /// The data roots ([`data_roots`]) and their subtrees listed: (relative path, listing) in order
    data: Option<crate::sort::channel::Receiver<Vec<(String, std::sync::Arc<ScanNode>)>>>,
    /// Directory trees of a Rojo project's `$path` mounts listed in parallel during Engine.Start
    rojo: FxHashMap<String, crate::sort::channel::Receiver<Option<std::sync::Arc<ScanNode>>>>,
    /// Whether this prescan schedules background directory listings (false for [`Prescan::none`])
    enabled: bool,
}

impl Prescan {
    /// A prescan that lists nothing ahead: [`Prescan::mount`] and [`Prescan::mount_data`] list what they mount (a
    /// template's mount, whose listings are the template's)
    pub(crate) fn none() -> Prescan {
        Prescan { roots: Vec::new(), early_roots: Vec::new(), data: None, rojo: FxHashMap::default(), enabled: false }
    }

    pub fn start(roots: &[String], reflection: &std::sync::Arc<Reflection>) -> Prescan {
        Prescan::start_for(roots, roots, reflection)
    }

    /// Starts listing layout and data roots before [`Reflection`] has finished loading, so NTFS
    /// directory scans overlap with both reflection deserialization and VM startup. Common service
    /// directories are scanned eagerly; any uncommon top-level directory is checked against
    /// reflection and scanned in order during [`Prescan::mount`].
    pub(crate) fn start_early(roots: &[String], place_roots: &[String]) -> Prescan {
        if crate::lua::modules::is_batch_frozen() {
            return Prescan { roots: Vec::new(), early_roots: Vec::new(), data: None, rojo: FxHashMap::default(), enabled: false };
        }
        let given = place_roots.to_vec();
        let early_roots: Vec<_> = roots
            .iter()
            .map(|root| {
                let (send, receive) = crate::sort::channel::channel();
                let path = root.clone();
                rayon::spawn(move || {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                        drop(send.send(scan_layout_root_early(&path)));
                    }));
                });
                (root.clone(), receive)
            })
            .collect();
        let (send, receive) = crate::sort::channel::channel();
        rayon::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let listed: Vec<(String, std::sync::Arc<ScanNode>)> = data_roots(&given).into_iter().flat_map(|(root, paths)| paths.into_iter().map(move |path| (root.clone(), path))).map(|(root, path)| { let node = listed(format!("{root}/{path}")); (path, node) }).collect();
                drop(send.send(listed));
            }));
        });
        Prescan { roots: Vec::new(), early_roots, data: Some(receive), rojo: FxHashMap::default(), enabled: true }
    }

    /// [`Prescan::start`] of layout roots `roots`, with the data roots of the place `place_roots` names
    /// ([`crate::mount::place_roots`]: a Rojo project file's folder when it is mounted without roots).
    pub fn start_for(roots: &[String], place_roots: &[String], reflection: &std::sync::Arc<Reflection>) -> Prescan {
        // In `ree run --batch`, OS worker threads share `batch_listed` directly instead of queuing
        // duplicate prescan jobs onto the global rayon pool.
        if crate::lua::modules::is_batch_frozen() {
            return Prescan { roots: Vec::new(), early_roots: Vec::new(), data: None, rojo: FxHashMap::default(), enabled: false };
        }
        let given = place_roots.to_vec();
        let layout: Vec<_> = roots
            .iter()
            .map(|root| {
                let (send, receive) = crate::sort::channel::channel();
                let (path, reflection) = (root.clone(), reflection.clone());
                rayon::spawn(move || {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                        drop(send.send(scan_layout_root(&path, &reflection)));
                    }));
                });
                (root.clone(), receive)
            })
            .collect();
        let (send, receive) = crate::sort::channel::channel();
        rayon::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let listed: Vec<(String, std::sync::Arc<ScanNode>)> = data_roots(&given).into_iter().flat_map(|(root, paths)| paths.into_iter().map(move |path| (root.clone(), path))).map(|(root, path)| { let node = listed(format!("{root}/{path}")); (path, node) }).collect();
                drop(send.send(listed));
            }));
        });
        Prescan { roots: layout, early_roots: Vec::new(), data: Some(receive), rojo: FxHashMap::default(), enabled: true }
    }

    /// Starts listing a Rojo tree's `$path` directories on the thread pool so scans overlap with `Engine.Start`
    pub(crate) fn start_rojo(&mut self, mounts: &[Mount]) {
        if !self.enabled || crate::lua::modules::is_batch_frozen() || template_files().is_some() {
            return;
        }
        for mount in mounts {
            let MountTarget::Path(raw) = &mount.target else { continue };
            let path = normalize(raw).trim_end_matches('/').to_string();
            if self.rojo.contains_key(&path) {
                continue;
            }
            let (send, receive) = crate::sort::channel::channel();
            let scan_path = path.clone();
            rayon::spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let found = std::fs::metadata(&scan_path).ok().is_some_and(|metadata| metadata.is_dir()).then(|| listed_now(scan_path));
                    drop(send.send(found));
                }));
            });
            self.rojo.insert(path, receive);
        }
    }

    /// Applies one Rojo tree [`Mount`], reusing its prescanned directory listing if ready
    pub(crate) fn mount_at(&mut self, engine: &Engine, spec: &Mount) -> Result<MountCounts, String> {
        let pre_node = if let MountTarget::Path(raw) = &spec.target {
            let path = normalize(raw).trim_end_matches('/').to_string();
            self.rojo.remove(&path).and_then(listing).flatten()
        } else {
            None
        };
        mount_at_with_node(engine, spec, pre_node)
    }

    /// The data roots' subtrees mounted from their listings (as mount_subtree mounts each, in
    /// [`data_roots`]' order; listed now if they were not listed ahead).
    pub fn mount_data(&mut self, engine: &Engine, roots: &[String]) {
        let listed = self.data.take().and_then(listing);
        let listed: Vec<(String, std::sync::Arc<ScanNode>)> = listed.unwrap_or_else(|| data_roots(roots).into_iter().flat_map(|(root, paths)| paths.into_iter().map(move |path| (root.clone(), path))).map(|(root, path)| { let node = self::listed(format!("{root}/{path}")); (path, node) }).collect());
        let approx: usize = listed.iter().map(|(_, node)| node.approx_instances).sum();
        engine.state.borrow_mut().dom.reserve(approx);
        for (relative, node) in listed {
            mount_scanned_subtree(engine, &relative, node);
        }
    }

    /// Layout root `root` mounted from its listing (listed now if it was not listed ahead).
    pub fn mount(&mut self, engine: &Engine, root: &str) -> MountCounts {
        if let Some(index) = self.early_roots.iter().position(|(path, _)| path == root)
            && let Some(entries) = listing(self.early_roots.remove(index).1)
        {
            let mut scanned = Vec::with_capacity(entries.len());
            for entry in entries {
                match entry {
                    EarlyEntry::Scanned(name, node) => {
                        if engine.reflection.class_by_name(&name).is_some_and(|c| c.service) {
                            scanned.push((name, node));
                        }
                    }
                    EarlyEntry::Deferred(name) => {
                        if engine.reflection.class_by_name(&name).is_some_and(|c| c.service) {
                            let node = listed(format!("{root}/{name}"));
                            scanned.push((name, node));
                        }
                    }
                }
            }
            return mount_scanned_layout_root(engine, scanned);
        }
        let listed = match self.roots.iter().position(|(path, _)| path == root) {
            Some(index) => listing(self.roots.remove(index).1),
            None => None,
        };
        mount_scanned_layout_root(engine, listed.unwrap_or_else(|| scan_layout_root(root, &engine.reflection)))
    }
}

/// What a [`Prescan`] job sent (None if it failed). A caller that is a thread of the pool the job went
/// to runs the jobs it queued there while it waits: a pool built on its caller's thread
/// (`use_current_thread`, rur's browser module, whose page has no other thread) runs a job that
/// thread spawned only when the thread yields to rayon, so blocking on the channel there waited forever.
fn listing<T: Send + 'static>(receive: crate::sort::channel::Receiver<T>) -> Option<T> {
    loop {
        match receive.try_recv() {
            Ok(listed) => return Some(listed),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return None,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if rayon::yield_local() != Some(rayon::Yield::Executed) {
                    return receive.recv().ok();
                }
            }
        }
    }
}

#[derive(Clone)]
struct CachedDataRoot {
    entries: Vec<(String, Vec<String>)>,
    external_dir: Option<String>,
    noted_paths: Vec<String>,
}

fn project_data_roots(project_root: &str) -> CachedDataRoot {
    let manifest = read_json(&format!("{project_root}/{DATA_ROOTS_FILE}"));
    let Some(paths) = manifest.as_ref().and_then(|m| m.get(DATA_ROOTS_KEY)).and_then(|p| p.as_array()) else {
        return CachedDataRoot { entries: Vec::new(), external_dir: None, noted_paths: Vec::new() };
    };
    let external = format!("{project_root}/external");
    crate::files::note_listing(Path::new(&external));
    let mut entries = Vec::new();
    let mut noted_paths = Vec::new();
    if let Ok(read) = std::fs::read_dir(&external) {
        for entry in read.flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            let source = format!("{external}/{name}/src");
            let mut found = Vec::new();
            for path in paths {
                let text = match path {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                let clean = text.strip_prefix(DATA_ROOTS_PREFIX).unwrap_or(&text).trim_end_matches('/').to_string();
                let full = format!("{source}/{clean}");
                crate::files::note(Path::new(&full));
                if !clean.is_empty() && Path::new(&full).is_dir() {
                    found.push(clean);
                }
                noted_paths.push(full);
            }
            if !found.is_empty() {
                entries.push((source, found));
            }
        }
    }
    CachedDataRoot { entries, external_dir: Some(external), noted_paths }
}

/// [`DATA_ROOTS_FILE`]'s [`DATA_ROOTS_KEY`] paths materialized from `<project>/external/<Name>/src`.
pub fn data_roots(roots: &[String]) -> Vec<(String, Vec<String>)> {
    use std::sync::{Mutex, OnceLock};
    static BATCH_DATA_ROOTS: OnceLock<Mutex<FxHashMap<String, CachedDataRoot>>> = OnceLock::new();
    let frozen = crate::lua::modules::is_batch_frozen();
    let template = template_files();
    let mut result = Vec::new();
    let mut seen = FxHashSet::default();
    for root in roots {
        let project_root = parent_path(&normalize(root));
        if project_root.is_empty() || !seen.insert(project_root.clone()) {
            continue;
        }
        if let Some(files) = &template {
            result.extend(files.data_root(&project_root).entries);
        } else if frozen {
            let cache = BATCH_DATA_ROOTS.get_or_init(|| crate::alloc::long_lived(Default::default));
            if let Some(cached) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&project_root).cloned() {
                crate::files::note(Path::new(&format!("{project_root}/{DATA_ROOTS_FILE}")));
                if let Some(ext) = &cached.external_dir {
                    crate::files::note_listing(Path::new(ext));
                }
                for p in &cached.noted_paths {
                    crate::files::note(Path::new(p));
                }
                result.extend(cached.entries);
                continue;
            }
            let computed = project_data_roots(&project_root);
            let stored = crate::alloc::long_lived(|| computed.clone());
            crate::alloc::long_lived(|| {
                cache.lock().unwrap_or_else(|e| e.into_inner()).insert(project_root, stored);
            });
            result.extend(computed.entries);
        } else {
            result.extend(project_data_roots(&project_root).entries);
        }
    }
    result
}

/// The Studio names of mounted scripts and folders whose names a file system cannot hold (a colon, a
/// slash, a trailing dot), from a sync tool's `<project>/<STUDIO_NAME_MAP>` (`{"files": {"<root>/<Service>/
/// .../<file>": {"studioPathParts": [...]}}}`): each entry maps a file's path to its Studio path parts,
/// and every mounted instance on that path whose name differs takes its Studio name, as the sync gives
/// it in Studio. Entries of roots that are not mounted, or whose instances are missing, change nothing.
/// Returns how many instances were renamed.
pub fn apply_studio_names(engine: &Engine, roots: &[String]) -> usize {
    let mut renamed = 0;
    let mut seen = FxHashSet::default();
    for root in roots {
        let normalized = normalize(root).trim_end_matches('/').to_string();
        let project_root = parent_path(&normalized);
        let root_name = normalized.rsplit('/').next().unwrap_or_default().to_string();
        if project_root.is_empty() || root_name.is_empty() || !seen.insert(normalized.clone()) {
            continue;
        }
        let Some(map) = read_json(&format!("{project_root}/{STUDIO_NAME_MAP}")) else { continue };
        let Some(files) = map.get("files").and_then(|f| f.as_object()) else { continue };
        for (key, entry) in files {
            let disk: Vec<&str> = key.split('/').collect();
            let Some(studio) = entry.get("studioPathParts").and_then(|p| p.as_array()) else { continue };
            let studio: Vec<&str> = studio.iter().filter_map(|part| part.as_str()).collect();
            if disk.len() != studio.len() || disk.len() < 3 || disk[0] != root_name {
                continue;
            }
            renamed += rename_studio_path(engine, &disk[1..], &studio[1..]);
        }
    }
    renamed
}

/// One name-map entry below a root (`Service/.../<file>` on disk and in Studio): walks the mounted
/// instances by either name and renames those whose Studio name differs.
fn rename_studio_path(engine: &Engine, disk: &[&str], studio: &[&str]) -> usize {
    let file_part = |part: &str| -> String {
        if INIT_SCRIPTS.iter().any(|(name, _)| part.eq_ignore_ascii_case(name)) {
            return String::new();
        }
        script_info(part).map(|(name, _)| name.to_string()).unwrap_or_else(|| part.to_string())
    };
    let game = engine.world().game;
    let Some(mut current) = services::find_service(engine, game, disk[0]) else { return 0 };
    let mut renamed = 0;
    let last = disk.len() - 1;
    for index in 1..disk.len() {
        let (disk_name, studio_name) = if index == last { (file_part(disk[index]), file_part(studio[index])) } else { (disk[index].to_string(), studio[index].to_string()) };
        if disk_name.is_empty() {
            break;
        }
        let mut state = engine.state.borrow_mut();
        let Some(child) = find_child(&state, current, &disk_name).or_else(|| find_child(&state, current, &studio_name)) else { return renamed };
        if state.dom.at(child).name.as_bytes() != studio_name.as_bytes() {
            core::raw_set_silent(&mut state, &engine.reflection, child, K::Name as NameId, Value::String(Str::from(studio_name.as_str())));
            renamed += 1;
        }
        current = child;
    }
    renamed
}

/// Mounts `<Root>/<RelativePath>` onto the instance at the same path below the DataModel.
pub fn mount_subtree(engine: &Engine, root: &str, relative: &str) -> MountCounts {
    mount_scanned_subtree(engine, relative, listed(format!("{root}/{relative}")))
}

fn mount_scanned_subtree(engine: &Engine, relative: &str, node: std::sync::Arc<ScanNode>) -> MountCounts {
    let mut mount = MountCounts::default();
    let segments: Vec<&str> = relative.split('/').collect();
    let reflection = &engine.reflection;
    if !reflection.class_by_name(segments[0]).is_some_and(|c| c.service) {
        return mount;
    }
    let game = engine.world().game;
    let Ok(mut current) = services::get_service(engine, game, segments[0]) else { return mount };
    for segment in &segments[1..] {
        let mut state = engine.state.borrow_mut();
        current = ensure_child(&mut state, reflection, current, segment, "Folder", &mut mount);
    }
    mount_directory(engine, &node, current, &mut mount, relative);
    keep_listing(engine, node);
    mount
}

fn stand_in_source(file: &str) -> Option<Rc<[u8]>> {
    match file {
        "ui-labs.luau" => Some(Rc::from(&include_bytes!("lua/packages/ui-labs.luau")[..])),
        _ => None,
    }
}

fn mount_stand_in(engine: &Engine, parent: InstanceId, name: &str, file: &str) -> bool {
    let reflection = &engine.reflection;
    let mut state = engine.state.borrow_mut();
    if find_child(&state, parent, name).is_some() {
        return false;
    }
    let Some(source) = stand_in_source(file) else { return false };
    let module = core::create_named(&mut state, reflection, reflection.k(KClass::ModuleScript).unwrap(), name);
    let instance = state.dom.at_mut(module);
    instance.set_source(Some(source));
    instance.set_stand_in(Some(Rc::from(file)));
    state.dom.attach(module, parent);
    true
}

/// Mounts package stand-ins where the place's Studio hierarchy has them (or, without a snapshot,
/// into ReplicatedStorage.Packages / ReplicatedStorage.*.Packages) unless the roots provide them.
pub fn mount_stand_in_packages(engine: &Engine, roots: &[String]) -> u32 {
    let mut mounted = 0;
    let game = engine.world().game;
    if let Some(snapshot) = find_hierarchy_snapshot(roots) {
        let Some(index) = load_studio_index(engine, &snapshot) else { return 0 };
        let limit = index.node_count();
        let mut ancestors = Vec::new();
        for &node in index.stand_ins() {
            let Ok(name) = std::str::from_utf8(index.name(node)) else { continue };
            let Some(file) = stand_in_file(name) else { continue };
            ancestors.clear();
            let mut cur = index.parent(node);
            let mut steps = 0usize;
            while cur != 0 && index.parent(cur) != 0 && steps < limit {
                ancestors.push(cur);
                cur = index.parent(cur);
                steps += 1;
            }
            let mut target = Some(game);
            for &ancestor in ancestors.iter().rev() {
                let state = engine.state.borrow();
                target = target.and_then(|t| state.dom.find_child(t, index.name(ancestor)));
            }
            if let Some(target) = target {
                let exists = find_child(&engine.state.borrow(), target, name).is_some();
                if !exists && mount_stand_in(engine, target, name, file) {
                    mounted += 1;
                }
            }
        }
        return mounted;
    }
    let replicated = find_child(&engine.state.borrow(), game, "ReplicatedStorage");
    let Some(replicated) = replicated else { return 0 };
    let candidates: Vec<InstanceId> = {
        let state = engine.state.borrow();
        let mut list: Vec<InstanceId> = find_child(&state, replicated, "Packages").into_iter().collect();
        for &child in &state.dom.at(replicated).children {
            if let Some(packages) = find_child(&state, child, "Packages") {
                list.push(packages);
            }
        }
        list
    };
    for folder in candidates {
        let exists = find_child(&engine.state.borrow(), folder, "ui-labs").is_some();
        if !exists && mount_stand_in(engine, folder, "ui-labs", "ui-labs.luau") {
            mounted += 1;
        }
    }
    mounted
}

/// Loads the Studio hierarchy of the place the roots belong to and serves Studio-only instances
/// from it (Hooks.Materialize). Returns the snapshot path used.
pub fn use_studio_hierarchy(engine: &Engine, roots: &[String]) -> Option<String> {
    let path = find_hierarchy_snapshot(roots)?;
    let index = load_studio_index(engine, &path)?;
    let mut sources = FxHashMap::default();
    for (_, file) in PACKAGE_STAND_INS {
        if let Some(source) = stand_in_source(file) {
            sources.insert(file.to_string(), source);
        }
    }
    let mut state = engine.state.borrow_mut();
    state.project.studio = Some(Studio { game: engine.world().game, index: index.clone() });
    state.project.stand_in_sources = sources;
    state.project.hierarchy_path = Some(path.clone());
    // A directory that holds only scripts stands for an instance the place keeps (a Part a script sits in, as a script
    // sync tool lays a place's scripts out: a published place holds those Parts while the source tree has only their
    // scripts): it takes the class the hierarchy gives its path, and is Studio-only otherwise (its properties are the
    // class's defaults; the place's own values are place content's: mount_place_content). A Folder, a script class or a
    // service there leaves it a Folder.
    let reflection = &engine.reflection;
    let folder = reflection.k(KClass::Folder);
    for id in std::mem::take(&mut state.project.implicit_dirs) {
        if state.dom.get(id).is_none() || Some(state.dom.at(id).class) != folder {
            continue;
        }
        let Some(node) = studio_node_of(&mut state, id) else { continue };
        let Some(class) = reflection.class_id(index.class_name(node)) else { continue };
        if Some(class) == folder || reflection.class(class).service || reflection.is_k(class, KClass::LuaSourceContainer) {
            continue;
        }
        state.dom.set_class(reflection, id, class);
        state.dom.at_mut(id).set_flag(flags::STUDIO_ONLY, true);
    }
    Some(path)
}

/// The model files below place-content directory `dir`, reached through the directories `up`, and its `init.meta.json` files
/// (`metas`); a link back to one of those directories is not followed, but noted in `loops` (the link, that directory).
fn place_content_files(dir: &Path, up: Option<&Above>, files: &mut Vec<PathBuf>, metas: &mut Vec<PathBuf>, loops: &mut Vec<(String, String)>) {
    crate::files::note_listing(dir);
    let Ok(read) = std::fs::read_dir(dir) else { return };
    let path = dir.to_string_lossy();
    let here = Above::new(&path, up);
    for entry in read.flatten() {
        let child = entry.path();
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if child.is_dir() {
            let via_link = !entry.file_type().is_ok_and(|kind| !kind.is_symlink());
            match via_link.then(|| here.looped_by(&child)).flatten() {
                Some(above) => loops.push((child.to_string_lossy().into_owned(), above.to_string())),
                None => place_content_files(&child, Some(&here), files, metas, loops),
            }
        } else if name.ends_with(".rbxm") || name.ends_with(".rbxmx") || name.ends_with(".rbx") {
            files.push(child);
        } else if name == "init.meta.json" {
            metas.push(child);
        }
    }
}

/// Place content: the instances a place stores that its hierarchy snapshot lists by name and class
/// only (a Studio-only Model is a default one: scale 1, no pivot, no sizes). `<repo>/data/place-content/
/// <Place>/<parent path>/*.rbxm` (or `.rbxmx`, `.rbx`) holds them as Studio serialized them: the directories below the place
/// are the path of the parent (`ReplicatedStorage/Shared/Rigs`), each file's
/// roots become its children and replace the snapshot's placeholders of the same names, and the
/// snapshot adds nothing below them (it can be older than the place). An `init.meta.json` there gives the place's instance at its
/// folder's path the values the place file stores for it, in Rojo's meta file form (`{ "properties": { ... }, "attributes": { ... } }`,
/// [`apply_meta`]): `<Place>/Players/init.meta.json` holds the place's Players' properties (CharacterAutoLoads, RespawnTime), as
/// a place file carries its services' values. Returns how many roots were mounted.
pub fn mount_place_content(engine: &Engine, hierarchy: &str) -> usize {
    // a standalone run has no checkout of its own: it reads place content only from a repo named with `--repo`
    let names_input_repo = !engine.options.repo.as_os_str().is_empty();
    if crate::is_standalone(&engine.options.repo) && !names_input_repo {
        return 0;
    }
    let Some(place) = Path::new(hierarchy).file_stem().map(|stem| stem.to_string_lossy().into_owned()) else { return 0 };
    let top = repo_path(engine, "data/place-content").join(&place);
    let mut files = Vec::new();
    let mut metas = Vec::new();
    let mut loops = Vec::new();
    place_content_files(&top, None, &mut files, &mut metas, &mut loops);
    for (link, above) in loops {
        engine.warn(format!("place content {}: a link back to {}, which would hold itself; not read", normalize(&link), normalize(&above)));
    }
    crate::sort::ord(&mut files);
    let mut mounted = 0;
    for file in files {
        let segments: Vec<String> = file.parent().and_then(|dir| dir.strip_prefix(&top).ok()).map(|rel| rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        let path = normalize(&file.to_string_lossy());
        let Some(service_name) = segments.first() else {
            engine.warn(format!("place content {path}: files go in the folder of their parent's path"));
            continue;
        };
        let game = engine.world().game;
        let Ok(mut parent) = services::get_service(engine, game, service_name) else {
            engine.warn(format!("place content {path}: {service_name} is not a service"));
            continue;
        };
        let mut missing = None;
        for segment in &segments[1..] {
            crate::lua::instance::materialize(engine, parent);
            match find_child(&engine.state.borrow(), parent, segment) {
                Some(child) => parent = child,
                None => {
                    missing = Some(segment.clone());
                    break;
                }
            }
        }
        if let Some(segment) = missing {
            engine.warn(format!("place content {path}: no {segment} in the place"));
            continue;
        }
        crate::lua::instance::materialize(engine, parent);
        let Some(plan) = mounted_plan(engine, &path) else {
            engine.warn(format!("place content {path}: does not read as a model file"));
            continue;
        };
        // (only the snapshot's placeholders give way, as imported bundles do)
        let names: FxHashSet<&[u8]> = plan.root_names().collect();
        let obsolete: Vec<InstanceId> = {
            let state = engine.state.borrow();
            state.dom.at(parent).children.iter().copied().filter(|&child| state.dom.at(child).has(flags::STUDIO_ONLY) && names.contains(state.dom.at(child).name.as_bytes())).collect()
        };
        // (a directory the hierarchy gave its class keeps what the source tree mounted in it: it moves into the stored
        // instance, a stored script of the same name giving way to the source tree's)
        let carried: Vec<(Str, Vec<InstanceId>)> = {
            let state = engine.state.borrow();
            obsolete
                .iter()
                .map(|&child| {
                    let kept = state.dom.at(child).children.iter().copied().filter(|&kid| !state.dom.at(kid).has(flags::STUDIO_ONLY)).collect();
                    (state.dom.at(child).name.clone(), kept)
                })
                .collect()
        };
        for child in obsolete {
            crate::lua::instance::set_parent(engine, child, None).ok();
        }
        for warning in plan.warnings() {
            engine.warn(warning.clone());
        }
        // (and the file is the whole subtree: the snapshot, which can be older than the place, adds nothing below it)
        let roots = plan.instantiate(engine, Some(parent));
        for (name, kids) in carried {
            let Some(root) = roots.iter().copied().find(|&root| engine.state.borrow().dom.at(root).name == name) else { continue };
            for kid in kids {
                let stored = {
                    let state = engine.state.borrow();
                    let kid_name = state.dom.at(kid).name.clone();
                    find_child(&state, root, &kid_name.to_str_lossy()).map(|stored| {
                        let script = |id: InstanceId| engine.reflection.is_k(state.dom.at(id).class, KClass::LuaSourceContainer);
                        (stored, script(stored) && script(kid))
                    })
                };
                match stored {
                    Some((stored, true)) => {
                        crate::lua::instance::set_parent(engine, stored, None).ok();
                    }
                    Some((_, false)) => continue,
                    None => {}
                }
                crate::lua::instance::set_parent(engine, kid, Some(root)).ok();
            }
        }
        let mut state = engine.state.borrow_mut();
        for &root in &roots {
            state.dom.at_mut(root).set_studio_node(StudioNode::None);
        }
        mounted += roots.len();
    }
    // (then the values the place stores for its own instances, a service's first)
    crate::sort::ord(&mut metas);
    for file in metas {
        let path = normalize(&file.to_string_lossy());
        let segments: Vec<String> = file.parent().and_then(|dir| dir.strip_prefix(&top).ok()).map(|rel| rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        let Some(service_name) = segments.first() else {
            engine.warn(format!("place content {path}: an init.meta.json goes in the folder of its instance's path (Players/init.meta.json)"));
            continue;
        };
        let game = engine.world().game;
        let Ok(mut target) = services::get_service(engine, game, service_name) else {
            engine.warn(format!("place content {path}: {service_name} is not a service"));
            continue;
        };
        let mut missing = None;
        for segment in &segments[1..] {
            crate::lua::instance::materialize(engine, target);
            match find_child(&engine.state.borrow(), target, segment) {
                Some(child) => target = child,
                None => {
                    missing = Some(segment.clone());
                    break;
                }
            }
        }
        if let Some(segment) = missing {
            engine.warn(format!("place content {path}: no {segment} in the place"));
            continue;
        }
        let Some(meta) = read_meta(engine, &path, true) else { continue };
        if let Some(class_name) = meta.class_name() {
            engine.warn(format!("place content {path}: className {class_name} names no class here (the place's instance is there); its values are applied"));
        }
        apply_meta(engine, target, meta, &path);
    }
    mounted
}

// Models and snapshots (rbx-dom -> engine instances)

/// A model or place file's instances, and what reading it noted. A Roblox archive (.rbx) is read as the standalone
/// .rbxl / .rbxm it holds, with the values it keeps in objects of their own written back first: rbx_binary reads the
/// stored scene without them and without an error, so a script's Source would come back empty (the format and the
/// reader: roblox-object-renderer's docs/archives.md). The notes are the archive reader's: content kept as objects
/// with no documented layout, which reads as empty, and what it read past. An archive it refuses is an error.
pub fn decode_model(bytes: &[u8]) -> Result<(WeakDom, Vec<String>), String> {
    let scene = match ror_archive::unwrap(bytes) {
        Ok(scene) => scene,
        // neither a Roblox file nor a ZIP: decoded as before, so the error is the parser's
        Err(ror_archive::Error::NotArchive) => return decode_scene(bytes).map(|dom| (dom, Vec::new())),
        Err(error) => return Err(format!("Roblox archive: {error}")),
    };
    let notes = archive_notes(&scene.report);
    decode_scene(&scene.bytes).map(|dom| (dom, notes))
}

/// What an archive's reader reported, as load warnings (the wording roblox-object-renderer gives them).
pub(crate) fn archive_notes(report: &ror_archive::Report) -> Vec<String> {
    let mut notes: Vec<String> = report
        .embedded_content
        .iter()
        .map(|content| {
            let plural = if content.values == 1 { "" } else { "s" };
            format!("{}.{}: {} value{plural} kept in the archive as content objects ({} bytes) that have no documented layout; read as empty", content.class, content.property, content.values, content.bytes)
        })
        .collect();
    notes.extend(report.warnings.iter().map(|warning| format!("Roblox archive: {warning}")));
    notes
}

/// A standalone binary or XML model or place.
fn decode_scene(bytes: &[u8]) -> Result<WeakDom, String> {
    if bytes.starts_with(b"<roblox!") {
        // Files from a newer Studio can store a property as a type our reflection database doesn't
        // expect (2026-09: Tags written as a SharedString); rbx_binary rejects the whole file. Retry
        // with that property left out of a copy of the database, so it's skipped (only non-rendering
        // metadata has done this so far).
        let mut first_error = None;
        let mut database: Option<rbx_reflection::ReflectionDatabase<'static>> = None;
        for _ in 0..8 {
            let result = match &database {
                Some(db) => rbx_binary::Deserializer::new().reflection_database(db).deserialize(bytes),
                None => rbx_binary::from_reader(bytes),
            };
            let error = match result {
                Ok(dom) => return Ok(dom),
                Err(error) => error.to_string(),
            };
            let Some((class, property)) = mismatched_property(&error) else { return Err(first_error.unwrap_or(error)) };
            let db = database.get_or_insert_with(|| rbx_reflection_database::get().expect("reflection database").clone());
            if !forget_property(db, &class, &property) {
                return Err(first_error.unwrap_or(error));
            }
            first_error.get_or_insert(error);
        }
        Err(first_error.unwrap_or_default())
    } else {
        // (properties rbx-dom's database does not know are read too, as rbx_binary reads them: a newer Studio's, which the
        // engine's reflection has)
        let options = rbx_xml::DecodeOptions::new().property_behavior(rbx_xml::DecodePropertyBehavior::ReadUnknown);
        rbx_xml::from_reader(bytes, options).map_err(|e| e.to_string())
    }
}

/// (class, property) of an rbx_binary "Type mismatch: Property Class.Name should be ..." error.
fn mismatched_property(error: &str) -> Option<(String, String)> {
    let rest = error.split("Type mismatch: Property ").nth(1)?;
    let (qualified, _) = rest.split_once(" should be ")?;
    let (class, property) = qualified.split_once('.')?;
    Some((class.to_string(), property.to_string()))
}

/// Removes `property` from the class that declares it (walking up from `class`); false if absent.
fn forget_property(db: &mut rbx_reflection::ReflectionDatabase<'static>, class: &str, property: &str) -> bool {
    let mut current = Some(class.to_string());
    while let Some(name) = current {
        let Some(descriptor) = db.classes.get_mut(name.as_str()) else { return false };
        if descriptor.properties.remove(property).is_some() {
            return true;
        }
        current = descriptor.superclass.as_ref().map(|s| s.to_string());
    }
    false
}

/// The enum the engine's reflection gives `class_name.property`, when it is an enum property.
pub(crate) fn engine_enum(reflection: &Reflection, class_name: &str, property: &str) -> Option<crate::reflection::EnumId> {
    let class = reflection.class_id(class_name)?;
    reflection.class_property(class, reflection.name_id(property)?)?.enum_type
}

/// The enum an rbx-dom Enum property holds (from rbx-dom's property descriptor, as Lune reads it).
fn dom_enum_name(class_name: &str, property: &str) -> Option<String> {
    let database = rbx_reflection_database::get().ok()?;
    let mut current = database.classes.get(class_name);
    while let Some(class) = current {
        if let Some(descriptor) = class.properties.get(property) {
            if let rbx_reflection::DataType::Enum(name) = &descriptor.data_type {
                return Some(name.to_string());
            }
            return None;
        }
        current = class.superclass.as_ref().and_then(|s| database.classes.get(s.as_ref()));
    }
    None
}

/// An rbx-dom Enum property value as the engine's enum item: by the engine's own reflection when it
/// gives the property an enum (data/reflection.json, a newer Studio than rbx-dom's database: an
/// InputBinding's Type and PrimaryModifier, KeyCode.MouseWheel), else by rbx-dom's descriptor, as
/// Lune reads it.
fn dom_enum_value(reflection: &Reflection, class_name: &str, property: &str, item: u32) -> Option<Value> {
    if let Some(enum_id) = engine_enum(reflection, class_name, property) {
        return reflection.enums[enum_id as usize].by_value.get(&(item as i64)).copied().map(Value::EnumItem);
    }
    let enum_name = dom_enum_name(class_name, property)?;
    let database = rbx_reflection_database::get().ok()?;
    let descriptor = database.enums.get(enum_name.as_str())?;
    let (item_name, _) = descriptor.items.iter().find(|(_, v)| **v == item)?;
    reflection.enum_item(&enum_name, item_name).map(Value::EnumItem)
}

/// ConvertLune: engine instances for the top-level instances of a decoded model (children of
/// `parent` when given), with properties converted up front.
pub fn convert_model(engine: &Engine, dom: &WeakDom, parent: Option<InstanceId>) -> Vec<InstanceId> {
    convert_instances(engine, dom, dom.root().children(), parent)
}

/// The saved Workspace's PhysicsSteppingMethod and its NextGenerationPhysicsSolver RolloutState value (0 Default,
/// 1 Disabled, 2 Enabled), which the engine's reflection has no member for: Studio 0.749 saves it as an enum token.
fn workspace_stepping(reflection: &Reflection, source: &rbx_dom_weak::Instance) -> (Option<EnumItemId>, Option<u32>) {
    if source.class.as_str() != "Workspace" { return (None, None); }
    let item = |property: &str| match source.properties.get(&rbx_dom_weak::ustr(property)) {
        Some(rbx_dom_weak::types::Variant::Enum(item)) => Some(item.to_u32()),
        _ => None,
    };
    let stepping = item("PhysicsSteppingMethod").and_then(|item| dom_enum_value(reflection, "Workspace", "PhysicsSteppingMethod", item)?.as_enum());
    (stepping, item("NextGenerationPhysicsSolver"))
}

fn mount_stepping(engine: &Engine, target: InstanceId, (method, solver): (Option<EnumItemId>, Option<u32>)) {
    if engine.options.physics && target == engine.world().workspace && let Some(method) = method
        && let Some(name) = engine.reflection.name_id("PhysicsSteppingMethod") {
        core::raw_set_silent(&mut engine.state.borrow_mut(), &engine.reflection, target, name, Value::EnumItem(method));
    }
    if engine.options.physics && target == engine.world().workspace && let Some(solver) = solver {
        crate::world::physics::set_place_solver(&mut engine.state.borrow_mut(), solver);
    }
}

struct SnapshotRoot {
    name: String,
    stepping: (Option<EnumItemId>, Option<u32>),
    class: String,
    as_root: ModelPlan,
    as_children: Option<ModelPlan>,
}

struct SnapshotPlan {
    roots: Vec<SnapshotRoot>,
}

impl SnapshotPlan {
    fn from_dom(reflection: &Reflection, dom: &WeakDom) -> SnapshotPlan {
        let roots = dom
            .root()
            .children()
            .iter()
            .map(|&root| {
                let source = dom.get_by_ref(root).unwrap();
                let as_root = ModelPlan::clone_compacted(&ModelPlan::new(reflection, dom, &[root]));
                let is_service = reflection.class_by_name(source.class.as_str()).is_some_and(|c| c.service);
                let as_children = is_service.then(|| ModelPlan::clone_compacted(&ModelPlan::new(reflection, dom, source.children())));
                SnapshotRoot {
                    name: source.name.clone(),
                    stepping: workspace_stepping(reflection, source),
                    class: source.class.to_string(),
                    as_root,
                    as_children,
                }
            })
            .collect();
        SnapshotPlan { roots }
    }

    fn instantiate(&self, engine: &Engine, parent: InstanceId) -> Vec<InstanceId> {
        let mut result = Vec::new();
        for root in &self.roots {
            let existing = root.as_children.as_ref().and_then(|_| {
                let state = engine.state.borrow();
                find_child(&state, parent, &root.name).filter(|&e| {
                    let class = state.dom.at(e).class;
                    &*engine.reflection.class(class).name == root.class.as_str() && engine.reflection.class(class).service
                })
            });
            match (existing, &root.as_children) {
                (Some(existing), Some(children)) => {
                    mount_stepping(engine, existing, root.stepping);
                    result.extend(children.instantiate(engine, Some(existing)));
                }
                _ => result.extend(root.as_root.instantiate(engine, Some(parent))),
            }
        }
        result
    }
}

/// Loads a Studio snapshot whose top-level instances become children of `parent` (a service
/// root's children merge into the existing service), with rotations as a client receives them.
pub fn load_snapshot(engine: &Engine, path: &Path, parent: InstanceId) -> Result<Vec<InstanceId>, String> {
    type Entry = (crate::files::Stamp, std::sync::Arc<SnapshotPlan>);
    static KEPT: std::sync::OnceLock<std::sync::Mutex<FxHashMap<String, Entry>>> = std::sync::OnceLock::new();
    let keep = crate::lua::modules::keeping_between_runs();
    let frozen = crate::lua::modules::is_batch_frozen();
    if keep {
        let path_key = path.to_string_lossy();
        let kept = KEPT.get_or_init(|| crate::alloc::long_lived(Default::default));
        let known = kept.lock().ok().and_then(|map| map.get(path_key.as_ref()).cloned());
        if frozen {
            if let Some((kept_stamp, plan)) = known {
                crate::files::note_stamp(path, Some(kept_stamp));
                return Ok(plan.instantiate(engine, parent));
            }
        }
        let stamp = crate::files::stamp(path);
        crate::files::note_stamp(path, stamp);
        if let Some((kept_stamp, plan)) = known {
            if Some(kept_stamp) == stamp {
                return Ok(plan.instantiate(engine, parent));
            }
        }
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let (mut dom, notes) = decode_model(&bytes)?;
        warn_notes(engine, &path_key, &notes);
        received::as_received(&mut dom);
        if let (Some(stamp), true) = (stamp, notes.is_empty()) {
            let plan = crate::alloc::long_lived(|| std::sync::Arc::new(SnapshotPlan::from_dom(&engine.reflection, &dom)));
            if let Ok(mut map) = kept.lock() {
                crate::alloc::long_lived(|| map.insert(path_key.into_owned(), (stamp, plan.clone())));
            }
            return Ok(plan.instantiate(engine, parent));
        }
        let mut result = Vec::new();
        for &root in dom.root().children() {
            let source = dom.get_by_ref(root).unwrap();
            let existing = {
                let state = engine.state.borrow();
                find_child(&state, parent, &source.name).filter(|&e| {
                    let class = state.dom.at(e).class;
                    &*engine.reflection.class(class).name == source.class.as_str() && engine.reflection.class(class).service
                })
            };
            if let Some(existing) = existing {
                if engine.options.physics { mount_stepping(engine, existing, workspace_stepping(&engine.reflection, source)); }
                result.extend(convert_instances(engine, &dom, source.children(), Some(existing)));
            } else {
                result.extend(convert_instances(engine, &dom, &[root], Some(parent)));
            }
        }
        return Ok(result);
    }
    crate::files::note(path);
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let (mut dom, notes) = decode_model(&bytes)?;
    warn_notes(engine, &path.to_string_lossy(), &notes);
    received::as_received(&mut dom);
    let mut result = Vec::new();
    for &root in dom.root().children() {
        let source = dom.get_by_ref(root).unwrap();
        let existing = {
            let state = engine.state.borrow();
            find_child(&state, parent, &source.name).filter(|&e| {
                let class = state.dom.at(e).class;
                &*engine.reflection.class(class).name == source.class.as_str() && engine.reflection.class(class).service
            })
        };
        if let Some(existing) = existing {
            if engine.options.physics { mount_stepping(engine, existing, workspace_stepping(&engine.reflection, source)); }
            result.extend(convert_instances(engine, &dom, source.children(), Some(existing)));
        } else {
            result.extend(convert_instances(engine, &dom, &[root], Some(parent)));
        }
    }
    Ok(result)
}

/// Deserializes a model file into detached instances, with rotations as a client receives them.
pub fn load_model(engine: &Engine, path: &Path) -> Result<Vec<InstanceId>, String> {
    crate::files::note(path);
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let (mut dom, notes) = decode_model(&bytes)?;
    warn_notes(engine, &path.to_string_lossy(), &notes);
    received::as_received(&mut dom);
    Ok(convert_model(engine, &dom, None))
}

#[inline]
fn paths_equal_ignore_case_ascii(source: &str, wanted_lower_slash: &[u8]) -> bool {
    let bytes = source.as_bytes();
    if bytes.len() != wanted_lower_slash.len() {
        return false;
    }
    for (&a, &b) in bytes.iter().zip(wanted_lower_slash.iter()) {
        let a = if a == b'\\' { b'/' } else { a.to_ascii_lowercase() };
        if a != b {
            return false;
        }
    }
    true
}

/// Walks the DataModel for the ModuleScript mounted from `path` (main.luau FindModuleByPath).
pub fn find_module_by_path(engine: &Engine, path: &str) -> Option<InstanceId> {
    let wanted = normalize(path).to_lowercase();
    let wanted_ascii = wanted.is_ascii();
    let wanted_bytes = wanted.as_bytes();
    let state = engine.state.borrow();
    let mut stack = vec![engine.world().game];
    while let Some(node) = stack.pop() {
        let instance = state.dom.at(node);
        if let Some(source) = instance.source_path() {
            let matched = if wanted_ascii && source.is_ascii() {
                paths_equal_ignore_case_ascii(source, wanted_bytes)
            } else {
                normalize(source).to_lowercase() == wanted
            };
            if matched {
                return Some(node);
            }
        }
        // Depth-first in child order
        for &child in instance.children.iter().rev() {
            stack.push(child);
        }
    }
    None
}

pub fn repo_path(engine: &Engine, relative: &str) -> PathBuf {
    engine.options.repo.join(relative)
}

#[cfg(test)]
mod root_listing_tests {
    use super::*;
    use crate::{Emulator, Options, mount::ProjectSpec};

    /// This thread's spare tables: where their children's entries are kept and whether every table is empty
    fn spare() -> Option<(*const (u32, u32, InstanceId), bool)> {
        let tables = SPARE_ROOT_LISTINGS.take()?;
        let seen = (tables.made.as_ptr(), tables.made.is_empty() && tables.runs.is_empty() && tables.listings.is_empty() && tables.spare.is_empty());
        SPARE_ROOT_LISTINGS.set(Some(tables));
        Some(seen)
    }

    /// A thread's mounts over several roots use the same tables one after another, emptied in between: a second mount of
    /// two roots that share a directory orders its children as the first did (as one listing of both roots' entries
    /// would), in the first mount's tables. Tables a mount grew far past their first size are freed, and the next mount
    /// starts with new ones.
    #[test]
    fn a_threads_mounts_reuse_their_listing_tables_emptied() {
        let dir = std::env::temp_dir().join(format!("ree-root-listings-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        for (root, names) in [("a", ["Alpha", "Epsilon", "Gamma"]), ("b", ["Beta", "Delta", "Zeta"])] {
            let shared = dir.join(root).join("ReplicatedStorage/Shared");
            std::fs::create_dir_all(&shared).unwrap();
            for name in names {
                std::fs::write(shared.join(format!("{name}.luau")), "return 1").unwrap();
            }
        }
        let roots: Vec<String> = ["a", "b"].iter().map(|root| dir.join(root).to_string_lossy().replace('\\', "/")).collect();
        let mount = || {
            let spec = ProjectSpec { roots: roots.clone(), ..ProjectSpec::default() };
            let emulator = Emulator::start(Engine::new(Options::default()).unwrap(), &spec).unwrap();
            emulator
                .run(
                    "Check",
                    r#"
                    local Names = {}
                    for _, Child in game:GetService("ReplicatedStorage").Shared:GetChildren() do
                        table.insert(Names, Child.Name)
                    end
                    assert(table.concat(Names, " ") == "Alpha Beta Delta Epsilon Gamma Zeta", table.concat(Names, " "))
                    "#,
                )
                .unwrap();
        };
        assert!(spare().is_none(), "a thread has no tables before its first mount");
        mount();
        let (first, emptied) = spare().expect("the first mount's tables stay with its thread");
        assert!(emptied);
        mount();
        let (second, emptied) = spare().expect("and the second's");
        assert!(emptied);
        assert_eq!(first, second, "the second mount filled the first's tables");

        let engine = Engine::new(Options::default()).unwrap();
        begin_root_listings(&engine);
        engine.state.borrow_mut().project.listed.as_mut().unwrap().made.reserve(RootListings::KEPT_GROWTH * RootListings::CHILDREN + 1);
        end_root_listings(&engine);
        assert!(spare().is_none(), "tables grown that far are not kept");
        mount();
        assert!(spare().is_some_and(|(_, emptied)| emptied));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod studio_index_tests {
    use super::*;
    use crate::{Emulator, Options, mount::ProjectSpec};

    fn unique_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ree-studio-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_json(extra_child: &str) -> String {
        format!(
            r#"{{"nodes":[
                {{"name":"Place","className":"DataModel","parent":-1}},
                {{"name":"ReplicatedStorage","className":"ReplicatedStorage","parent":0}},
                {{"name":"Packages","className":"Folder","parent":1}},
                {{"name":"ui-labs","className":"ModuleScript","parent":2}},
                {{"name":"Workspace","className":"Workspace","parent":0}},
                {{"name":"{extra_child}","className":"Part","parent":4}},
                {{"name":"HiddenScript","className":"Script","parent":4}}
            ]}}"#
        )
    }

    fn load_studio_index_test(path: &str, cache: &Path) -> Option<std::sync::Arc<StudioIndex>> {
        load_studio_index_in(path, &[cache.to_path_buf()], Some(cache))
    }

    #[test]
    fn studio_index_store_rejects_truncated_bitflip_and_older_version_files() {
        let dir = unique_dir("corrupt");
        let cache = dir.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let snap = dir.join("Place.json");
        let json = sample_json("ArenaA");
        std::fs::write(&snap, &json).unwrap();
        let snap_str = snap.to_string_lossy().replace('\\', "/");
        let hash = hash_bytes_128(json.as_bytes());
        let cached = studio_cache_file(&cache, hash);

        // 1) Truncated file (writer died halfway)
        std::fs::write(&cached, b"REESTUD1\x02\x00\x00\x00truncated").unwrap();
        assert!(StudioIndex::open_mapped(&cached).is_none());
        let rebuilt = load_studio_index_test(&snap_str, &cache).expect("rebuilds over truncated file");
        assert_eq!(rebuilt.node_count(), 7);
        assert_eq!(rebuilt.stand_ins(), &[4]);
        assert_eq!(rebuilt.class_name(6), "Part");
        assert_eq!(rebuilt.name(6), b"ArenaA");
        // Disk file is now valid and directly mappable.
        let remapped = StudioIndex::open_mapped(&cached).expect("rebuilt cache maps cleanly");
        assert_eq!(remapped.name(6), b"ArenaA");

        // 2) Same-length bit flip inside payload (name bytes) must be caught by checksum
        let mut flipped = std::fs::read(&cached).unwrap();
        let pos = flipped.windows(6).position(|w| w == b"ArenaA").expect("ArenaA in payload");
        flipped[pos] ^= 0x01;
        let flipped_file = dir.join("bitflip.studio");
        std::fs::write(&flipped_file, &flipped).unwrap();
        assert!(StudioIndex::open_mapped(&flipped_file).is_none(), "same-length bit flip must fail checksum");

        // 3) Older layout version in header (v1 / v0 / old magic)
        for bad_ver in [0u32, 1u32] {
            let mut old_ver = std::fs::read(&cached).unwrap();
            old_ver[8..12].copy_from_slice(&bad_ver.to_le_bytes());
            let older_file = dir.join(format!("old-ver-{bad_ver}.studio"));
            std::fs::write(&older_file, &old_ver).unwrap();
            assert!(StudioIndex::open_mapped(&older_file).is_none(), "version {bad_ver} must be rejected");
        }
        let mut old_magic = std::fs::read(&cached).unwrap();
        old_magic[..8].copy_from_slice(b"REESTUD0");
        let older_magic_file = dir.join("old-magic.studio");
        std::fs::write(&older_magic_file, &old_magic).unwrap();
        assert!(StudioIndex::open_mapped(&older_magic_file).is_none(), "old magic must be rejected");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn studio_index_store_is_safe_under_concurrent_writers() {
        let dir = unique_dir("concurrent");
        let cache = dir.join("cache");
        let snap = dir.join("Place.json");
        std::fs::write(&snap, sample_json("ArenaC")).unwrap();
        let snap_str = snap.to_string_lossy().replace('\\', "/");

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let b = barrier.clone();
            let s = snap_str.clone();
            let c = cache.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let idx = load_studio_index_test(&s, &c).expect("concurrent load succeeds");
                assert_eq!(idx.node_count(), 7);
                assert_eq!(idx.name(6), b"ArenaC");
                assert_eq!(idx.class_name(6), "Part");
                assert_eq!(idx.stand_ins(), &[4]);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // Verify no leftover temporary files remain beside the immutable store file.
        let leftover_tmp: Vec<_> = std::fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmp.is_empty(), "leftover tmp files: {leftover_tmp:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn studio_index_store_invalidates_same_tick_edit_immediately_and_after_window() {
        let dir = unique_dir("same-tick");
        let cache = dir.join("cache");
        let snap = dir.join("Place.json");
        let first = sample_json("Arena1");
        let second = sample_json("Arena2");
        let third = sample_json("Arena3");
        assert_eq!(first.len(), second.len());
        assert_eq!(first.len(), third.len());

        std::fs::write(&snap, &first).unwrap();
        let orig_mtime = std::fs::metadata(&snap).unwrap().modified().unwrap();
        let snap_str = snap.to_string_lossy().replace('\\', "/");
        let idx1 = load_studio_index_test(&snap_str, &cache).unwrap();
        assert_eq!(idx1.name(6), b"Arena1");

        // Overwrite immediately with identical byte length AND identical mtime (exact same-tick edit).
        std::fs::write(&snap, &second).unwrap();
        std::fs::File::options().write(true).open(&snap).unwrap().set_modified(orig_mtime).unwrap();
        let idx2 = load_studio_index_test(&snap_str, &cache).unwrap();
        assert_eq!(idx2.name(6), b"Arena2", "immediate same-tick edit must not return stale data");

        // Rewrite again with identical length + original mtime, then query past the 2 s recency window.
        // Because the recent stamp was never cached, the lookup after the window must STILL see Arena3.
        std::fs::write(&snap, &third).unwrap();
        std::fs::File::options().write(true).open(&snap).unwrap().set_modified(orig_mtime).unwrap();
        let after_window = std::time::SystemTime::now() + std::time::Duration::from_secs(3);
        let idx3 = load_studio_index_in_at(&snap_str, &[cache.clone()], Some(&cache), || after_window).unwrap();
        assert_eq!(idx3.name(6), b"Arena3", "same-tick edit observed after recency window must not return stale data");

        // A cold build lasting over 2 s must sample the clock again after the build so a file whose
        // mtime is recent at build completion is not cached against the old content's hash.
        let slow_first = sample_json("Slow01");
        let slow_second = sample_json("Slow02");
        assert_eq!(slow_first.len(), slow_second.len());
        let slow_snap = dir.join("SlowPlace.json");
        let slow_str = slow_snap.to_string_lossy().replace('\\', "/");
        std::fs::write(&slow_snap, &slow_first).unwrap();
        let build_start = std::time::SystemTime::now() - std::time::Duration::from_secs(3);
        let build_end = std::time::SystemTime::now();
        let mut ticks = [build_start, build_end].into_iter();
        let idx_slow1 = load_studio_index_in_at(&slow_str, &[cache.clone()], Some(&cache), || ticks.next().unwrap_or(build_end)).unwrap();
        assert_eq!(idx_slow1.name(6), b"Slow01");
        let slow_mtime = std::fs::metadata(&slow_snap).unwrap().modified().unwrap();
        std::fs::write(&slow_snap, &slow_second).unwrap();
        std::fs::File::options().write(true).open(&slow_snap).unwrap().set_modified(slow_mtime).unwrap();
        let idx_slow2 = load_studio_index_in_at(&slow_str, &[cache.clone()], Some(&cache), || after_window).unwrap();
        assert_eq!(idx_slow2.name(6), b"Slow02", "post-build recency check must use post-build time");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn studio_index_store_sweeps_old_generations() {
        let dir = unique_dir("sweep");
        let cache = dir.join("cache");
        let snap = dir.join("Place.json");
        let snap_str = snap.to_string_lossy().replace('\\', "/");

        for i in 0..20u32 {
            std::fs::write(&snap, sample_json(&format!("Gen{i:03}"))).unwrap();
            let idx = load_studio_index_test(&snap_str, &cache).unwrap();
            assert_eq!(idx.name(6), format!("Gen{i:03}").as_bytes());
        }
        let studio_files: Vec<_> = std::fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".studio"))
            .collect();
        assert!(
            studio_files.len() <= STUDIO_INDEX_MAX_FILES,
            "expected at most {STUDIO_INDEX_MAX_FILES} .studio files, found {}",
            studio_files.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hash128_streaming_matches_single_shot() {
        let sample: Vec<u8> = (0..1027).map(|i| ((i * 37 + 11) & 0xff) as u8).collect();
        let expected = hash_bytes_128(&sample);
        for chunk_size in [1usize, 3, 7, 8, 9, 13, 64, 500] {
            let mut h = Hash128::new();
            for chunk in sample.chunks(chunk_size) {
                h.update(chunk);
            }
            assert_eq!(h.finish(), expected, "chunk_size={chunk_size}");
        }
    }

    #[test]
    fn studio_index_reads_shared_dir_without_writing_to_it() {
        let dir = unique_dir("shared-ro");
        let shared = dir.join("shared");
        let isolated = dir.join("isolated");
        let snap = dir.join("Place.json");
        std::fs::write(&snap, sample_json("SharedHit")).unwrap();
        let snap_str = snap.to_string_lossy().replace('\\', "/");

        // Populate shared store once.
        let idx1 = load_studio_index_test(&snap_str, &shared).unwrap();
        assert_eq!(idx1.name(6), b"SharedHit");

        // Now load using isolated write_dir + read-only shared_dir with a fresh file copy (different path key).
        let snap2 = dir.join("PlaceCopy.json");
        std::fs::write(&snap2, sample_json("SharedHit")).unwrap();
        let snap2_str = snap2.to_string_lossy().replace('\\', "/");
        let idx2 = load_studio_index_in(&snap2_str, &[isolated.clone(), shared.clone()], Some(&isolated)).unwrap();
        assert_eq!(idx2.name(6), b"SharedHit");
        // Isolated dir was NOT even created because the read-only shared dir hit!
        assert!(!isolated.exists(), "shared hit should not need to write into isolated dir");

        // Miss in shared dir writes ONLY to isolated dir, never to shared dir.
        let snap3 = dir.join("PlaceMiss.json");
        std::fs::write(&snap3, sample_json("IsolatedOnly")).unwrap();
        let snap3_str = snap3.to_string_lossy().replace('\\', "/");
        let shared_before: Vec<_> = std::fs::read_dir(&shared).unwrap().flatten().map(|e| e.file_name()).collect();
        let idx3 = load_studio_index_in(&snap3_str, &[isolated.clone(), shared.clone()], Some(&isolated)).unwrap();
        assert_eq!(idx3.name(6), b"IsolatedOnly");
        let shared_after: Vec<_> = std::fs::read_dir(&shared).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(shared_before, shared_after, "override miss must never write to shared dir");
        assert!(isolated.exists(), "override miss must write to isolated dir");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn studio_index_cold_and_warm_mount_stand_ins_and_materialize_identically() {
        let dir = unique_dir("parity");
        let cache = dir.join("cache");
        let place_root = dir.join("place_src");
        std::fs::create_dir_all(place_root.join("ReplicatedStorage/Packages")).unwrap();
        std::fs::create_dir_all(place_root.join("Workspace/ArenaX")).unwrap();
        std::fs::write(place_root.join("Workspace/ArenaX/Child.luau"), "return 1").unwrap();
        std::fs::create_dir_all(dir.join(SNAPSHOTS_DIR)).unwrap();
        std::fs::write(dir.join(SNAPSHOTS_DIR).join("Place.json"), sample_json("ArenaX")).unwrap();
        std::fs::write(
            dir.join(PLACES_FILE),
            r#"{"environments":[{"name":"Place","projectFile":"place_src/default.project.json"}]}"#,
        )
        .unwrap();

        let root_str = place_root.to_string_lossy().replace('\\', "/");
        let mut results = Vec::new();
        for _pass in 0..2 {
            // Pass 0 builds `.studio` cold; pass 1 hits the mmapped `.studio` file warm.
            let mut opts = Options::default();
            opts.repo = cache.clone();
            let spec = ProjectSpec { roots: vec![root_str.clone()], ..ProjectSpec::default() };
            let emu = Emulator::start(Engine::new(opts).unwrap(), &spec).unwrap();
            emu.run(
                "Check",
                r#"
                local pkgs = game:GetService("ReplicatedStorage"):FindFirstChild("Packages")
                assert(pkgs and pkgs:FindFirstChild("ui-labs"), "stand-in ui-labs missing")
                local arena = workspace:FindFirstChild("ArenaX")
                assert(arena and arena.ClassName == "Part", "implicit dir should take Part class from hierarchy")
                assert(workspace:FindFirstChild("HiddenScript") == nil, "Studio-only non-standin script must stay absent")
                print("ok", arena.ClassName, pkgs["ui-labs"].ClassName)
                "#,
            )
            .unwrap();
            let out: Vec<String> = emu.output().into_iter().map(|l| format!("{}:{}", l.kind, l.message)).collect();
            results.push(out);
        }
        assert_eq!(results[0], results[1], "cold vs warm mmap mount must match");
        assert!(results[0].iter().any(|l| l == "print:ok Part ModuleScript"), "unexpected output: {:?}", results[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_module_by_path_matches_case_and_separators() {
        let dir = unique_dir("find-module");
        let root = dir.join("src");
        std::fs::create_dir_all(root.join("ReplicatedStorage/UI")).unwrap();
        let file = root.join("ReplicatedStorage/UI/Button.luau");
        std::fs::write(&file, "return 1").unwrap();
        let spec = ProjectSpec { roots: vec![root.to_string_lossy().replace('\\', "/")], ..ProjectSpec::default() };
        let emu = Emulator::start(Engine::new(Options::default()).unwrap(), &spec).unwrap();
        let forward = file.to_string_lossy().replace('\\', "/");
        let backward = forward.replace('/', "\\");
        let upper = forward.to_ascii_uppercase();
        let a = find_module_by_path(&emu.engine, &forward).expect("forward path");
        assert_eq!(find_module_by_path(&emu.engine, &backward), Some(a));
        assert_eq!(find_module_by_path(&emu.engine, &upper), Some(a));
        assert_eq!(find_module_by_path(&emu.engine, &format!("{forward}.missing")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kept_read_json_does_not_cache_failed_parses() {
        let dir = unique_dir("kept-json");
        let file = dir.join("config.json");
        let path_str = file.to_string_lossy().replace('\\', "/");
        // Missing file returns None and later creation invalidates the cached absence.
        assert!(kept_read_json(&path_str).is_none());
        // Write invalid JSON of exact length 11, then replace with valid JSON of the same length
        // immediately (can share the same filesystem timestamp tick).
        std::fs::write(&file, "{broken   !").unwrap();
        assert!(kept_read_json(&path_str).is_none(), "malformed JSON must return None");
        std::fs::write(&file, r#"{"ok":true}"#).unwrap();
        let parsed = kept_read_json(&path_str).expect("valid JSON after failed parse must not stay cached as None");
        assert_eq!(parsed["ok"], serde_json::json!(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Rojo `$path` prescanning produces the exact same DataModel (instances, order, serials, attributes, ignored specs)
    /// as a non-prescanned template mount, and cached `.meta.json` plans preserve warnings on malformed/invalid files.
    #[test]
    fn rojo_prescan_and_cached_meta_preserve_exact_parity_and_warnings() {
        let dir = unique_dir("rojo-prescan-meta");
        std::fs::create_dir_all(dir.join("src/Shared/Sub")).unwrap();
        std::fs::write(dir.join("src/Shared/Sub/init.luau"), "return 1").unwrap();
        std::fs::write(dir.join("src/Shared/Sub/Item.luau"), "return 2").unwrap();
        std::fs::write(dir.join("src/Shared/Sub/Item.meta.json"), r#"{"ignoreUnknownInstances":true,"attributes":{"Level":3,"Kind":"ok"}}"#).unwrap();
        std::fs::write(dir.join("src/Shared/Sub/Skip.spec.luau"), "return 0").unwrap();
        std::fs::write(dir.join("src/Shared/Sub/Bad.luau"), "return 3").unwrap();
        std::fs::write(dir.join("src/Shared/Sub/Bad.meta.json"), r#"{"properties":{"NoSuchProperty":1}}"#).unwrap();
        std::fs::write(dir.join("src/Shared/Sub/Remote.model.json"), r#"{"className":"RemoteEvent","id":"rem-id","attributes":{"Ch":"main"}}"#).unwrap();
        std::fs::write(
            dir.join("default.project.json"),
            r#"{"name":"Check","globIgnorePaths":["**/*.spec.luau"],"tree":{"$className":"DataModel","ReplicatedStorage":{"Shared":{"$path":"src/Shared"}}}}"#,
        )
        .unwrap();

        let project_file = dir.join("default.project.json");
        let spec = ProjectSpec { rojo: Some(crate::rojo::Tree::read(&project_file, None).unwrap()), ..Default::default() };
        let template = crate::mount::DomTemplate::new(spec.clone());
        let dump_and_warnings = |emu: &Emulator| {
            let state = emu.engine.state.borrow();
            let instances: Vec<String> = (0..state.dom.slot_count())
                .filter_map(|i| state.dom.id_at_slot(i as u32))
                .map(|id| {
                    let inst = state.dom.at(id);
                    format!("{} {} {}", inst.serial, emu.engine.reflection.class(inst.class).name, state.dom.full_name(&emu.engine.reflection, id))
                })
                .collect();
            let warns: Vec<String> = state.output.entries.iter().filter(|e| e.kind == "warn").map(|e| e.message.to_string()).collect();
            (instances, warns)
        };
        let plain = Emulator::start(Engine::new(Options::default()).unwrap(), &spec).unwrap();
        let (plain_dom, plain_warns) = dump_and_warnings(&plain);
        assert!(plain_warns.iter().any(|w| w.contains("NoSuchProperty")), "expected warning on invalid meta: {plain_warns:?}");
        plain
            .run(
                "Verify",
                r#"
                local Sub = game:GetService("ReplicatedStorage").Shared.Sub
                assert(Sub:FindFirstChild("Skip.spec") == nil)
                assert(Sub.Item:GetAttribute("Level") == 3 and Sub.Item:GetAttribute("Kind") == "ok")
                assert(Sub.Remote.ClassName == "RemoteEvent" and Sub.Remote:GetAttribute("Ch") == "main")
                "#,
            )
            .unwrap();

        let first_tpl = Emulator::from_template(Engine::new(Options::default()).unwrap(), &template).unwrap();
        let second_tpl = Emulator::from_template(Engine::new(Options::default()).unwrap(), &template).unwrap();
        assert_eq!(dump_and_warnings(&first_tpl), (plain_dom.clone(), plain_warns.clone()));
        assert_eq!(dump_and_warnings(&second_tpl), (plain_dom, plain_warns));
        second_tpl
            .run(
                "VerifyTpl",
                r#"
                local Sub = game:GetService("ReplicatedStorage").Shared.Sub
                assert(Sub.Item:GetAttribute("Level") == 3 and Sub.Item:GetAttribute("Kind") == "ok")
                "#,
            )
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

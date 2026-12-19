//! ModuleScript loading (port of `runtime/engine/modules.luau`): instance requires, Roblox
//! require-by-string (./, ../, @self, @game, @<Service>), per-script environments, Roblox-style
//! caching and cyclic-require errors. The chunk itself runs in the prelude's `Require` (so a module
//! may yield while loading); these are its Rust halves.

use std::rc::Rc;

use mlua::{chunk::Compiler, prelude::*};
use rustc_hash::FxHashMap;

use super::{instance::materialize, instance_value, raw::instance_of_ud};
use crate::{Engine, InstanceId, K, NameId, dom::flags, value::Value};

#[path = "module_store.rs"]
pub(crate) mod store;

use store::StoredBytes;
pub(crate) use store::sha256;

#[derive(PartialEq, Eq)]
enum Status {
    Loading,
    Done,
    Error,
}

struct Record {
    status: Status,
    result: Option<LuaValue>,
    /// What a require of a module that failed raises (Status::Error)
    failure: &'static str,
    waiting: Vec<LuaThread>,
    /// The thread its chunk runs on (Status::Loading)
    owner: Option<LuaThread>,
}

/// What a require of a module whose chunk raised raises (measured: tools/parity/probes/require_errors.luau)
const LOAD_FAILED: &str = "Requested module experienced an error while loading";
/// What a require of a module whose chunk returned anything but one value raises, every later require too (measured, a 0.747
/// client and server: tools/parity/probes/engine_threads.luau)
const NOT_ONE_VALUE: &str = "Module code did not return exactly one value";
/// What a require of a module that is loading in the chain of loads now running raises
const RECURSIVE: &str = "Requested module was required recursively";
/// What a require of a path raises where no Luau function called require (`coroutine.create(require)`): measured, a 0.747 playing
/// client, tools/parity/probes/script_env.luau
const NO_LUAU_CALLER: &str = "require must be called by a Luau function in this context (e.g. function() require(...) end)";

impl Record {
    fn loading() -> Self {
        Record { status: Status::Loading, result: None, failure: LOAD_FAILED, waiting: Vec::new(), owner: None }
    }
}

/// The VM a script runs in (lua/vms.rs): the game's, the Studio VM, or an Actor's ([`vm_key`]). Each has its own `_G` and its own
/// copy of every module it requires.
pub use super::vms::{Vm, vm_key};

/// A module record's key: its VM, the module, and whether it is the harness's own copy of a module of the harness's own tree
/// ([`harness_owned`], [`private_realm`]): at identity 2 the harness's code runs in the game's VM, and its own modules are its
/// alone (game code that requires one gets a copy of its own), while the game's modules it requires are the game's
pub(crate) type RecordKey = (Vm, InstanceId, bool);

#[derive(Default)]
pub struct ModuleRecords {
    records: FxHashMap<RecordKey, Record>,
    /// The modules whose chunk a require is running now, outermost first: each was required from the chunk (or a thread that
    /// chunk runs) of the one before, without a yield between ([`require_run`])
    loading_now: Vec<RecordKey>,
    /// A harness's modules were mounted ([`mark_harness_tree`]): a require by path may name one of them
    pub(crate) harness_mounted: bool,
    /// The parallel phases running (actors.rs)
    pub parallel: super::actors::Parallel,
    /// Source files of the modules required so far (`--dependencies`: what a run read)
    files: rustc_hash::FxHashSet<String>,
    /// Every source file read so far (required modules', JSON modules', Source reads)
    read: rustc_hash::FxHashSet<String>,
    /// Sources (and bytecode) read ahead on other threads ([`Prefetch`])
    prefetch: Option<std::sync::Arc<Prefetch>>,
    /// Compiled bytecode cached per script (keyed against the exact compiled source bytes) so repeated
    /// `debug.loadmodule` loads skip re-compiling unchanged source
    bytecode: FxHashMap<InstanceId, (Rc<[u8]>, StoredBytes)>,
    /// Compiled bytecode cached per script for `--native` `debug.loadmodule` (compiled with mutable sandbox globals)
    loadmodule_bytecode: FxHashMap<InstanceId, (Rc<[u8]>, StoredBytes)>,
    /// Loaded `debug.loadmodule` chunk templates (keyed against exact source bytes and full name) so repeated
    /// `debug.loadmodule` calls clone the immutable `Proto` and its native machine code instead of re-loading/re-JITing
    loadmodule_templates: FxHashMap<InstanceId, (Rc<[u8]>, String, LuaFunction)>,
    /// Loaded JSON `debug.loadmodule` inner closure templates keyed by `(path, full_name, bjson_ptr)` so repeated
    /// JSON `debug.loadmodule` calls clone the closure into a fresh environment instead of reloading bytecode/closures
    json_loadmodule_templates: FxHashMap<InstanceId, (Rc<str>, String, usize, LuaFunction)>,
    /// Single stateless no-op cleanup function returned by `debug.loadmodule`
    noop_cleanup: Option<LuaFunction>,
    /// Parsed JSON module values cached per engine so repeated `debug.loadmodule` loads skip re-reading and re-parsing
    json_cache: FxHashMap<String, std::sync::Arc<serde_json::Value>>,
    /// Compact binary JSON payloads cached per engine (pointing into mmap store or heap)
    bjson_cache: FxHashMap<String, StoredBytes>,
    /// Deferred native compilation ([`defer_codegen`]): module chunks loaded as bytecode only,
    /// compiled to native code later by [`compile_deferred`]
    deferred: Option<std::collections::VecDeque<LuaFunction>>,
    /// Module chunks load as bytecode only and stay interpreted ([`interpret_modules`])
    interpreted: bool,
    /// Every chunk of the VM runs in the interpreter, the engine's own included ([`interpret_all`]):
    /// loading a module leaves native code generation off
    interpret_all: bool,
    /// On-demand tiered JIT (`--native`): chunks load without eager codegen and hot Protos compile in place
    tiered_jit: bool,
    /// Set once `globals::start` has finished loading engine boot chunks and restored the VM's post-boot JIT mode
    #[cfg_attr(not(feature = "jit"), allow(dead_code))]
    boot_finished: bool,
    /// Whether stored bytecode loads lazily ([`set_lazy_chunks`]); None: as the VM's mode decides ([`lazy_chunks`])
    lazy: Option<bool>,
    /// The modules whose pinned file lost its text, each warned of once ([`source_lost`])
    pub(crate) lost_sources: rustc_hash::FxHashSet<InstanceId>,
    /// The bytecode of the files this engine's requires pinned unread ([`crate::dom::ScriptSource::pinned_file`]), by
    /// their content's digest: a clone of the module, or an Actor's VM, loads the code the first require loaded
    /// whatever the file, the process's kept sources or the module store hold by then
    pinned_bytecode: FxHashMap<[u8; 32], StoredBytes>,
    /// Module chunks this engine compiled from their text (not loaded from bytecode compiled ahead: [`Prefetch`],
    /// [`reuse_compiled_modules`]); a loopback run's second side compiles none of the modules both sides require
    pub text_compiles: u32,
    /// The chunk names a source text's later compiles take ([`ChunkKey`] -> its slot in the VM's table of first chunks, the name)
    chunk_names: FxHashMap<ChunkKey, (i64, Rc<str>)>,
}

/// A source text a VM compiled: its VM, its length and its 64-bit hash
type ChunkKey = (Vm, usize, u64);

impl ModuleRecords {
    /// A script got another source: the prefetched bytecode of the old one is stale.
    pub fn forget_bytecode(&mut self, script: InstanceId) {
        self.bytecode.remove(&script);
        self.loadmodule_bytecode.remove(&script);
        self.loadmodule_templates.remove(&script);
        self.json_loadmodule_templates.remove(&script);
    }
}

impl Drop for ModuleRecords {
    fn drop(&mut self) {
        store::flush_all();
    }
}

/// Module sources read ahead: the native app's engine worker starts one with the files the story
/// required the last time it was mounted (see `runtime.rs`), so their reads and their compilation
/// to bytecode (`luau_compile`, the same compiler options, no Lua state involved) run on other
/// threads while the engine starts and mounts. A require takes a file's bytes from here when they
/// are ready (else it reads the file as before); the bytecode is used only for the unpatched
/// source it was compiled from and a successful compile, so a chunk loads exactly as if it had
/// been compiled on the spot (compile errors take the ordinary path).
pub struct Prefetch {
    ready: std::sync::Mutex<std::collections::HashMap<String, FileRead>>,
}

/// A source's text as a read keeps it: held, or its file's ([`crate::files::FileText`]: a Luau file whose bytecode is
/// known, named with its content's digest). A module is loaded from its bytecode, and its text is wanted only by a
/// `.Source` read, a profile's listing, the determinism patch of a `.vide.values` module, or a compile from text after
/// bytecode that did not load.
///
/// Whether a file's text is held with it or left in the file is a matter of who may write the file meanwhile
/// ([`holds_text`]). A batch runs on files that stay as they are (`ree run --batch`: [`set_batch_frozen`]): its kept
/// sources hold bytecode (mapped from the module store) and no source text, and a file the module store knows by its
/// stamp is never opened ([`load_file`]). Any other run holds the text its bytecode was compiled from, read with the
/// require, so that `.Source`, a clone and an Actor's VM keep giving that text when the file is written during the run.
/// Either way a text is the text of the bytecode beside it or there is none: a file's text left in the file is checked
/// against the digest when it is read, and what the file holds instead is never given in its place.
#[derive(Clone)]
pub(crate) enum Text {
    Held(std::sync::Arc<[u8]>),
    File(std::sync::Arc<crate::files::FileText>),
}

impl Text {
    /// The text's length in bytes
    fn len(&self) -> usize {
        match self {
            Text::Held(bytes) => bytes.len(),
            Text::File(file) => file.len(),
        }
    }

    /// The text: held, or read from its file now (None when the file no longer holds the text of its digest)
    fn bytes(&self) -> Option<std::sync::Arc<[u8]>> {
        match self {
            Text::Held(bytes) => Some(bytes.clone()),
            Text::File(file) => file.bytes().cloned(),
        }
    }

    /// Whether `source` is this text: the same allocation or equal bytes, or, of a file's text not read, the same
    /// length and SHA-256
    fn is(&self, source: &[u8]) -> bool {
        let same = |bytes: &[u8]| bytes.len() == source.len() && (std::ptr::eq(bytes.as_ptr(), source.as_ptr()) || *bytes == *source);
        match self {
            Text::Held(bytes) => same(bytes),
            Text::File(file) => match file.peek() {
                Some(bytes) => same(bytes),
                None => file.len() == source.len() && store::sha256(source) == *file.digest(),
            },
        }
    }
}

/// A file read for a require: its text ([`Text`]), the text's standard bytecode when it was found or compiled, and the
/// text's hash ([`text_hash`]) when the read took it
#[derive(Clone)]
struct FileRead {
    text: Text,
    bytecode: Option<StoredBytes>,
    hash: Option<u64>,
    /// The state of the file this content is of ([`crate::files::FileStamp`]): the stamp the file was read under (the
    /// same before the read and after it), or the stamp the module store knew the content by. None when the file moved
    /// during the read, and of a read that is not a file's own ([`kept_read`])
    stamp: Option<crate::files::FileStamp>,
    /// Whether `stamp` answers for the content from then on ([`crate::files::StampedRead::settled`], measured from the
    /// read's start): a cache that keeps the read takes a later, equal stamp of the file for this content only then
    settled: bool,
}

/// Whether a file's read keeps its text held: when the caller takes the text's bytes (`want_text`), and in every run
/// that is not a batch on frozen files ([`set_batch_frozen`]). There a file may be written while the run goes on, and
/// the text the bytecode was compiled from is the script's `Source` for the rest of the run ([`Text`]).
fn holds_text(want_text: bool) -> bool {
    want_text || !is_batch_frozen()
}

thread_local! {
    /// How many files this thread loaded by their stamp alone ([`load_file`]: the module store knew the file's content
    /// by its stamp and had that content's bytecode, so the file was not opened)
    static STAMP_LOADS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The files this thread loaded without opening them, by their stamp ([`load_file`]).
pub fn stamp_loads() -> u64 {
    STAMP_LOADS.with(std::cell::Cell::get)
}

/// Reads the file `path` for a require or a source read. A Luau file read to be compiled (`lua_source` and
/// `compile_bytecode`) goes through the module store `disk`:
/// - When the text is not held (`hold_text` false: a batch's require, [`holds_text`]), the store may know the file by
///   its stamp ([`crate::files::FileStamp`]: volume, file id, length, modification and change time;
///   [`store::KIND_SOURCE_STAT`]) and hold the bytecode of the content it had then. The file is then not opened: its
///   bytecode is the store's, mapped, and its text is a [`Text::File`] that nothing may ever read.
/// - Else the file is read between two takes of its stamp ([`crate::files::read_stamped`]). A stamp the store knows
///   gives the content's digest without hashing; else the content is hashed. Its bytecode is looked up by the content's
///   key, or compiled now (`compile_now`) and stored. The stamp is stored with the content's digest when it is strict
///   (a file system with file ids and change times), the same before and after the read, and settled: both of its
///   times lie more than [`crate::files::FileStamp::SETTLE`] before the read began, so a write that leaves the stamp as
///   it is (within one tick of the file system's clock after this read) is not possible any more. The age is taken from
///   the read's start ([`crate::files::StampedRead::settled`]), not from now: the compile between the two, or a wait
///   for a processor, would else pass for the stamp's age. A file written a moment ago is simply read again the next
///   time, and stored then.
///
/// With its bytecode, the file's text is left in the file (`hold_text` false) or kept in the [`Text::File`] it was read
/// into. Any other file is read whole and held.
fn load_file(path: &str, lua_source: bool, compile_bytecode: bool, compile_now: bool, hold_text: bool, disk: Option<&store::Store>) -> std::io::Result<FileRead> {
    let file = std::path::Path::new(path);
    if !(lua_source && compile_bytecode) {
        let read = crate::files::read_stamped(file)?;
        let (stamp, settled) = (read.stamp, read.settled());
        return Ok(FileRead { text: Text::Held(std::sync::Arc::from(read.bytes.into_boxed_slice())), bytecode: None, hash: None, stamp, settled });
    }
    if let (Some(disk), false) = (disk, hold_text) {
        if let Some(stamp) = crate::files::file_stamp(file).filter(crate::files::FileStamp::strict) {
            if let Some(digest) = disk.source_digest(path, &stamp) {
                let key = store::EntryKey { kind: store::KIND_STD_BYTECODE, hash: digest, source_len: stamp.len };
                if let Some(bytecode) = disk.get(&key) {
                    crate::profiler::caches::hit(crate::profiler::caches::Cache::Bytecode);
                    STAMP_LOADS.with(|count| count.set(count.get() + 1));
                    let text = Text::File(crate::files::FileText::deferred(path, stamp.len, digest));
                    // (the store keeps settled stamps only)
                    return Ok(FileRead { text, bytecode: Some(bytecode), hash: Some(digest_hash(&digest)), stamp: Some(stamp), settled: true });
                }
            }
        }
    }
    let read = crate::files::read_stamped(file)?;
    let (stamp, settled) = (read.stamp, read.settled());
    let source = read.bytes;
    // (a state of the file the store knows: its content's digest is the store's, and its bytecode is looked up by it
    // without the text being hashed. When holding text for a live run, hash the bytes we actually read so a stale
    // stamp entry can never pair old bytecode with new text.)
    let known = match (disk, stamp, hold_text) {
        (Some(disk), Some(stamp), false) if stamp.strict() => disk.source_digest(path, &stamp),
        _ => None,
    };
    let known_key = known.map(|digest| store::EntryKey { kind: store::KIND_STD_BYTECODE, hash: digest, source_len: source.len() as u64 });
    let mut bytecode = known_key.as_ref().and_then(|key| disk.and_then(|store| store.get(key)));
    let key = match (&bytecode, known_key) {
        (Some(_), Some(key)) => key,
        _ => store::key_for(store::KIND_STD_BYTECODE, &source),
    };
    let hash = digest_hash(&key.hash);
    if bytecode.is_none() {
        bytecode = disk.and_then(|store| store.get(&key));
    }
    if bytecode.is_some() {
        crate::profiler::caches::hit(crate::profiler::caches::Cache::Bytecode);
    } else if compile_now {
        if let Ok(compiled) = compiler().compile(&source) {
            let arc: std::sync::Arc<[u8]> = std::sync::Arc::from(compiled.into_boxed_slice());
            if let Some(disk) = disk {
                disk.put(key, arc.clone());
            }
            bytecode = Some(StoredBytes::owned(arc));
        }
    }
    if let (Some(disk), Some(stamp)) = (disk, stamp) {
        if stamp.strict() && settled && known != Some(key.hash) {
            disk.note_source(path, &stamp, &key.hash);
        }
    }
    let text = match (&bytecode, hold_text) {
        (Some(_), false) => Text::File(crate::files::FileText::deferred(path, source.len() as u64, key.hash)),
        (Some(_), true) => Text::File(crate::files::FileText::held(path, key.hash, std::sync::Arc::from(source.into_boxed_slice()))),
        (None, _) => Text::Held(std::sync::Arc::from(source.into_boxed_slice())),
    };
    Ok(FileRead { text, bytecode, hash: Some(hash), stamp, settled })
}

/// A source text's 64-bit hash, by which a VM matches the texts it compiled ([`ChunkKey`]): the first eight bytes of the
/// text's SHA-256. The module store's key of a text's bytecode holds that digest, so a file read through the store is
/// hashed once for both ([`compile_std_keyed`]), and the process's kept sources keep it with the text ([`Kept`]): a later
/// VM, or a batch's later job, hashes none of the files an earlier one read.
fn text_hash(source: &[u8]) -> u64 {
    #[cfg(test)]
    TEXT_HASHES.with(|count| count.set(count.get() + 1));
    digest_hash(&store::sha256(source))
}

#[cfg(test)]
thread_local! {
    /// How many texts this thread hashed for a chunk key alone ([`text_hash`]: not with a read, from the store's key)
    static TEXT_HASHES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// [`text_hash`] of the text with this SHA-256
fn digest_hash(digest: &[u8; 32]) -> u64 {
    u64::from_le_bytes([digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7]])
}

/// A text's standard bytecode, from the module store or compiled now and put there, and the text's hash ([`text_hash`],
/// taken from the store's key of it)
fn compile_std_keyed(store: Option<&store::Store>, source: &[u8]) -> (Option<StoredBytes>, u64) {
    let key = store::key_for(store::KIND_STD_BYTECODE, source);
    let hash = digest_hash(&key.hash);
    if let Some(found) = store.and_then(|s| s.get(&key)) {
        crate::profiler::caches::hit(crate::profiler::caches::Cache::Bytecode);
        return (Some(found), hash);
    }
    let Ok(compiled) = compiler().compile(source) else { return (None, hash) };
    let arc: std::sync::Arc<[u8]> = std::sync::Arc::from(compiled.into_boxed_slice());
    if let Some(store) = store {
        store.put(key, arc.clone());
    }
    (Some(StoredBytes::owned(arc)), hash)
}

/// What [`parse_bjson`] says of a JSON module that runs the source Rojo writes for it, not its value
/// ([`crate::project::data_files::json_module`]: a string holding NUL, or deep nesting, which a client's compiler refuses)
pub(crate) const JSON_RUNS_SOURCE: &str = "the module runs the source Rojo writes for it";

fn parse_bjson_cached(store: Option<&store::Store>, source: &[u8]) -> Result<StoredBytes, String> {
    let key = store::key_for(store::KIND_BINARY_JSON, source);
    if let Some(found) = store.and_then(|s| s.get(&key)).filter(|b| store::validate_bjson(b)) {
        return Ok(found);
    }
    // (read as `rojo build` 7.6.1 reads a JSON module: lenient JSONC, strict JSON as serde_json reads it)
    let parsed = crate::project::data_files::json_module(source)?.ok_or_else(|| JSON_RUNS_SOURCE.to_string())?;
    let encoded = store::encode_bjson(&parsed);
    let arc: std::sync::Arc<[u8]> = std::sync::Arc::from(encoded.into_boxed_slice());
    if let Some(store) = store {
        store.put(key, arc.clone());
    }
    Ok(StoredBytes::owned(arc))
}

impl Prefetch {
    /// Reads `paths` ahead, with the default repo's module store (a host whose engines are that repo's)
    pub fn start(paths: Vec<String>) -> std::sync::Arc<Prefetch> {
        Self::start_with(store::default_store(), paths)
    }

    /// Reads `paths` ahead for a run of `repo` (its engine's options'): what the reading ahead compiles is kept in that
    /// run's module store, where its requires look and where the run keeps the rest of its state. With the default
    /// repo's store, a run of another repo left its bytecode in a folder none of its later runs read.
    pub fn start_in(repo: &std::path::Path, paths: Vec<String>) -> std::sync::Arc<Prefetch> {
        Self::start_with(store::for_repo(repo), paths)
    }

    fn start_with(disk: Option<std::sync::Arc<store::Store>>, paths: Vec<String>) -> std::sync::Arc<Prefetch> {
        let prefetch = std::sync::Arc::new(Prefetch { ready: std::sync::Mutex::new(std::collections::HashMap::new()) });
        let shared = prefetch.clone();
        let _ = std::thread::Builder::new().name("rur-prefetch".into()).spawn(move || {
            use rayon::prelude::*;
            let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(4).thread_name(|_| "rur-prefetch".into()).build() else { return };
            pool.install(|| {
                paths.par_iter().for_each(|path| {
                    let lua_source = path.ends_with(".lua") || path.ends_with(".luau");
                    let Ok(read) = load_file(path, lua_source, true, true, holds_text(false), disk.as_deref()) else { return };
                    if path.ends_with(".json") {
                        if let Some(source) = read.text.bytes() {
                            let _ = parse_bjson_cached(disk.as_deref(), &source);
                        }
                    }
                    if let Ok(mut ready) = shared.ready.lock() {
                        ready.insert(path.clone(), read);
                    }
                });
            });
            if let Some(disk) = disk {
                disk.flush();
            }
        });
        prefetch
    }

    /// The read of `path` made ahead, handed over once. Outside a batch on frozen files the file may have been written
    /// since: the read is handed over only when its stamp answers for the content ([`FileRead::settled`]) and is the
    /// file's whole stamp now ([`crate::files::FileStamp`]: its id, length and both of its times), else it is dropped
    /// and the caller reads the file as it is.
    fn take(&self, path: &str) -> Option<FileRead> {
        let read = self.ready.lock().ok()?.remove(path)?;
        if is_batch_frozen() {
            return Some(read);
        }
        let fresh = read.settled && read.stamp.as_ref().is_some_and(crate::files::FileStamp::strict) && crate::files::file_stamp(std::path::Path::new(path)) == read.stamp;
        fresh.then_some(read)
    }
}

/// Uses `prefetch` for this engine's requires.
pub fn use_prefetch(engine: &Engine, prefetch: std::sync::Arc<Prefetch>) {
    engine.modules.borrow_mut().prefetch = Some(prefetch);
}

/// A file's bytes: prefetched when they are ready, from the process's compiled sources when it
/// keeps them ([`reuse_compiled_modules`]), else read now. When `compile_bytecode` is false, a
/// cache miss skips compiling standard `require` bytecode (used by JSON reads and `--native`
/// `debug.loadmodule`, which compiles with its own mutable-sandbox compiler).
fn read_file_opts(engine: &Engine, path: &str, compile_bytecode: bool) -> std::io::Result<(std::sync::Arc<[u8]>, Option<StoredBytes>)> {
    let read = read_file_hashed(engine, path, compile_bytecode, true)?;
    read_bytes(path, read)
}

/// A read's text and bytecode, for a caller that takes the bytes: a file's text that is not held is read now, and when
/// the file no longer holds the text its bytecode was of (edited since), the file is read as it is, a new source
fn read_bytes(path: &str, read: FileRead) -> std::io::Result<(std::sync::Arc<[u8]>, Option<StoredBytes>)> {
    match read.text.bytes() {
        Some(bytes) => Ok((bytes, read.bytecode)),
        None => {
            let bytes = std::fs::read(path)?;
            crate::files::count_source_read(bytes.len());
            Ok((std::sync::Arc::from(bytes.into_boxed_slice()), None))
        }
    }
}

/// A file's read ([`FileRead`]): prefetched, from the process's compiled sources, else read now ([`load_file`]), with
/// the text's hash ([`text_hash`]) when the read took it: the module store's key of the text's bytecode holds it, and
/// the process's kept sources keep it with the text. `want_text`: the caller takes the text's bytes ([`read_bytes`]);
/// a require does not, and a Luau file with bytecode is then not held, or not even read.
fn read_file_hashed(engine: &Engine, path: &str, compile_bytecode: bool, want_text: bool) -> std::io::Result<FileRead> {
    let prefetch = engine.modules.borrow().prefetch.clone();
    if let Some(taken) = prefetch.and_then(|prefetch| prefetch.take(path)) {
        let file_path = std::path::Path::new(path);
        crate::files::note(file_path);
        crate::files::note_strict_source(file_path, taken.stamp);
        return Ok(taken);
    }
    if let Some(compiled) = COMPILED.get() {
        let disk = store::for_engine(engine);
        return compiled.read_with_store(path, compile_bytecode, want_text, disk.as_deref());
    }
    let file_path = std::path::Path::new(path);
    crate::files::note(file_path);
    let lua_source = path.ends_with(".lua") || path.ends_with(".luau");
    // (the text's bytecode from the store, when it is there: a text without it is compiled when its chunk loads)
    let disk = if compile_bytecode && lua_source { store::for_engine(engine) } else { None };
    let read = load_file(path, lua_source, compile_bytecode, false, holds_text(want_text), disk.as_deref())?;
    crate::files::note_strict_source(file_path, read.stamp);
    Ok(read)
}

#[cfg(test)]
fn read_file(engine: &Engine, path: &str) -> std::io::Result<(std::sync::Arc<[u8]>, Option<StoredBytes>)> {
    read_file_opts(engine, path, true)
}

/// Module sources and their bytecode kept by a process that runs many VMs (the render service,
/// serve.rs, or `ree run --batch`): a file that is in the state it was read in ([`Known`]) is
/// neither read nor compiled again.
struct CompiledSources {
    entries: std::sync::RwLock<std::collections::HashMap<String, CompiledSource>>,
}

/// (the state of the file it was read in, the kept source, whether a lasting thread made it)
type CompiledSource = (Known, std::sync::Arc<Kept>, bool);

/// The state of a file a kept source was read in. A service, whose files are edited between its runs and during them,
/// takes a kept source for the file's content only by the file's whole stamp ([`crate::files::FileStamp`]: its volume
/// and id, its length, its modification time and its change time). The length and the modification time alone
/// ([`crate::files::Stamp`], what a query of the path gives) are the same after a same-length edit whose modification
/// time is put back, and after another file of that length and time is renamed into its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Known {
    /// What a query of the path gave before the read: compared first, without opening the file
    plain: crate::files::Stamp,
    /// The stamp the content was read under; None when the file moved during the read or the entry was made by a batch
    /// on frozen files, which takes no stamps
    full: Option<crate::files::FileStamp>,
    /// Whether `full` answers for the content from the read on ([`crate::files::StampedRead::settled`])
    settled: bool,
}

impl Known {
    /// Of a read made without looking at the file's stamps (a batch on frozen files): never the file's state later
    fn unchecked(len: u64) -> Known {
        Known { plain: crate::files::Stamp { len, modified: 0, directory: false }, full: None, settled: false }
    }

    fn of(plain: crate::files::Stamp, read: &FileRead) -> Known {
        Known { plain, full: read.stamp, settled: read.settled }
    }

    /// Whether the file at `path`, whose plain stamp is `plain` now, is in this state: the plain stamps agree, the
    /// read's stamp answered for the content, and the file's whole stamp now is that stamp. A stamp that was fresh when
    /// the file was read answers for nothing (a write within the same tick of the file system's clock leaves it as it
    /// is), so such a file is read again until a read finds its stamp settled.
    fn is_now(&self, path: &std::path::Path, plain: crate::files::Stamp) -> bool {
        self.plain == plain && self.settled && self.full.as_ref().is_some_and(crate::files::FileStamp::strict) && crate::files::file_stamp(path) == self.full
    }
}

/// A kept source: its text ([`Text`]: a Luau file with bytecode keeps no text, only where to read it), its standard
/// bytecode when it has one, and the text's hash ([`text_hash`]) once a read took it (with the bytecode, from the
/// store's key) or a require asked for it
struct Kept {
    text: Text,
    bytecode: Option<StoredBytes>,
    hash: std::sync::OnceLock<u64>,
}

/// A kept source's hash, taken now when nothing took it before (once for the process: later reads find it)
fn kept_hash(entry: &Kept) -> u64 {
    *entry.hash.get_or_init(|| match &entry.text {
        Text::Held(bytes) => text_hash(bytes),
        Text::File(file) => digest_hash(file.digest()),
    })
}

/// What a read of a kept source gives ([`FileRead`]): a Luau file read to be compiled carries its text's hash
fn kept_read(entry: &Kept, hashed: bool) -> FileRead {
    FileRead { text: entry.text.clone(), bytecode: entry.bytecode.clone(), hash: if hashed { Some(kept_hash(entry)) } else { entry.hash.get().copied() }, stamp: None, settled: false }
}

/// A hash already known, as a kept source holds it
fn known_hash(hash: Option<u64>) -> std::sync::OnceLock<u64> {
    hash.map(std::sync::OnceLock::from).unwrap_or_default()
}

thread_local! {
    /// A thread that ends with its job ([`precompile`]'s): what it keeps sits in a heap that outlives
    /// it, so a lasting thread copies it to its own on first use
    static TRANSIENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A read as a kept source; `keeping`: its text (or the name of its file) copied to this thread's long-lived heap
/// (crate::alloc), away from the compiler's garbage.
fn kept(read: FileRead, keeping: bool) -> std::sync::Arc<Kept> {
    if !keeping {
        return std::sync::Arc::new(Kept { text: read.text, bytecode: read.bytecode, hash: known_hash(read.hash) });
    }
    crate::alloc::long_lived(|| {
        let text = match &read.text {
            Text::Held(bytes) => Text::Held(std::sync::Arc::from(&**bytes)),
            Text::File(file) => Text::File(file.copied()),
        };
        std::sync::Arc::new(Kept { text, bytecode: read.bytecode, hash: known_hash(read.hash) })
    })
}

static COMPILED: std::sync::OnceLock<CompiledSources> = std::sync::OnceLock::new();
/// Process-wide cache of `--native` `debug.loadmodule` bytecode (compiled with mutable sandbox globals)
/// so parallel `--batch` or `--service` workers compile each module from text once.
static LOADMODULE_COMPILED: std::sync::OnceLock<std::sync::RwLock<std::collections::HashMap<String, (crate::files::Stamp, std::sync::Arc<(std::sync::Arc<[u8]>, StoredBytes)>)>>> = std::sync::OnceLock::new();
/// Process-wide cache of parsed JSON modules shared across `--batch` or `--service` workers.
static JSON_CACHE: std::sync::OnceLock<std::sync::RwLock<std::collections::HashMap<String, (crate::files::Stamp, std::sync::Arc<serde_json::Value>)>>> = std::sync::OnceLock::new();
/// Process-wide cache of compact binary JSON payloads shared across `--batch` or `--service` workers.
static BJSON_CACHE: std::sync::OnceLock<std::sync::RwLock<std::collections::HashMap<String, (crate::files::Stamp, StoredBytes)>>> = std::sync::OnceLock::new();
/// Process-wide cache of determinism-patched module bytecode (`.vide.values`), keyed by path and raw source bytes.
static PATCHED_BYTECODE: std::sync::OnceLock<
    std::sync::RwLock<FxHashMap<String, (std::sync::Arc<[u8]>, StoredBytes)>>,
> = std::sync::OnceLock::new();
/// Single-flight deduplication for cold bytecode compiles during `ree run --batch` so parallel
/// workers starting together compile each shared module once instead of N times simultaneously.
struct SingleFlight<V> {
    inflight: std::sync::Mutex<FxHashMap<String, FlightSlot<V>>>,
}

/// One key's flight: its owner's result once it has one, and what its waiters wait on
type FlightSlot<V> = std::sync::Arc<(std::sync::Mutex<Option<Result<V, String>>>, std::sync::Condvar)>;

/// What a waiter of a flight whose owner unwound before it had a result is answered with
const FLIGHT_OWNER_UNWOUND: &str = "the thread that was reading this file panicked before it had a result";

/// A flight's owner: when it goes, with a result or unwinding from a panic in its work, the flight's waiters are
/// answered and the key is free again. Without it an owner that panicked left its waiters on the condition variable for
/// ever, and every later run of the key waiting behind them.
struct FlightOwner<'a, V> {
    flight: &'a SingleFlight<V>,
    key: &'a str,
    slot: FlightSlot<V>,
}

impl<V> Drop for FlightOwner<'_, V> {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.slot;
        {
            let mut result = lock.lock().unwrap_or_else(|e| e.into_inner());
            if result.is_none() {
                *result = Some(Err(FLIGHT_OWNER_UNWOUND.to_string()));
            }
        }
        cvar.notify_all();
        // (only this flight's own entry: a later owner of the key has another slot)
        let mut map = self.flight.inflight.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(self.key).is_some_and(|current| std::sync::Arc::ptr_eq(current, &self.slot)) {
            map.remove(self.key);
        }
    }
}

impl<V: Clone> SingleFlight<V> {
    fn new() -> Self {
        Self { inflight: std::sync::Mutex::new(FxHashMap::default()) }
    }

    fn run(&self, key: &str, f: impl FnOnce() -> Result<V, String>) -> Result<V, String> {
        let (slot, owner) = {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(key) {
                (existing.clone(), false)
            } else {
                let created: FlightSlot<V> = std::sync::Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
                map.insert(key.to_string(), created.clone());
                (created, true)
            }
        };
        if owner {
            // (dropped at the end of this block or by a panic in `f`: either way the waiters wake and the key is freed)
            let owner = FlightOwner { flight: self, key, slot };
            let res = f();
            *owner.slot.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(res.clone());
            res
        } else {
            let (lock, cvar) = &*slot;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while guard.is_none() {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            guard.as_ref().unwrap().clone()
        }
    }
}

static COMPILED_FLIGHT: std::sync::OnceLock<SingleFlight<std::sync::Arc<Kept>>> = std::sync::OnceLock::new();
static LOADMODULE_FLIGHT: std::sync::OnceLock<SingleFlight<StoredBytes>> = std::sync::OnceLock::new();
/// True during `ree run --batch`: files on disk stay constant for the batch, skipping redundant `stat()`
/// checks and duplicate precompile threads across parallel workers.
static BATCH_FROZEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_batch_frozen(frozen: bool) {
    BATCH_FROZEN.store(frozen, std::sync::atomic::Ordering::Relaxed);
}

pub fn is_batch_frozen() -> bool {
    BATCH_FROZEN.load(std::sync::atomic::Ordering::Relaxed)
}

impl CompiledSources {
    /// `path`'s source, its optional standard bytecode and its text's hash ([`FileRead`]), checked against the file now
    /// unless running inside a frozen one-shot `--batch` or a one-shot `--native` process that does not outlive its run.
    /// `want_text`: the caller takes the text's bytes (see [`load_file`]).
    fn read_with_store(&self, path: &str, compile_bytecode: bool, want_text: bool, disk: Option<&store::Store>) -> std::io::Result<FileRead> {
        let keeping = keeping_between_runs();
        self.read_as(path, compile_bytecode, want_text, disk, keeping, is_batch_frozen() || !keeping)
    }

    /// [`Self::read_with_store`] of a process that keeps its sources between runs (`keeping`) or not, and that answers
    /// from what it kept without a look at the file (`one_shot`: a batch on frozen files, a process that ends with its
    /// run) or only for a file in the state it was read in ([`Known`]: a service)
    fn read_as(&self, path: &str, compile_bytecode: bool, want_text: bool, disk: Option<&store::Store>, keeping: bool, one_shot: bool) -> std::io::Result<FileRead> {
        let lasting = !TRANSIENT.with(std::cell::Cell::get);
        let lua_source = path.ends_with(".lua") || path.ends_with(".luau");
        // (a Luau file read to be compiled: its require matches the text by its hash)
        let hashed = compile_bytecode && lua_source;
        // (an entry serves this read unless it is a Luau file's read without bytecode and the bytecode is wanted now)
        let serves = |entry: &Kept| !hashed || entry.bytecode.is_some();
        // (a kept text gets its bytecode, and with it the text's hash from the store's key of it)
        let upgraded = |entry: &Kept| -> std::io::Result<FileRead> {
            let source = entry.text.bytes().ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
            let (bytecode, hash) = compile_std_keyed(disk, &source);
            Ok(FileRead { text: entry.text.clone(), bytecode, hash: Some(hash), stamp: None, settled: false })
        };
        if one_shot {
            crate::files::note(std::path::Path::new(path));
            if let Some((_, entry, _)) = self.entries.read().ok().and_then(|entries| entries.get(path).cloned()) {
                if serves(&entry) {
                    crate::profiler::caches::hit(crate::profiler::caches::Cache::Bytecode);
                    return Ok(kept_read(&entry, hashed));
                }
            }
            let flight = COMPILED_FLIGHT.get_or_init(SingleFlight::new);
            let flight_key = if compile_bytecode { format!("c:{path}") } else { format!("r:{path}") };
            let entry = flight
                .run(&flight_key, || {
                    let read = match self.entries.read().ok().and_then(|entries| entries.get(path).cloned()) {
                        Some((_, existing, _)) if serves(&existing) => return Ok(existing),
                        Some((_, existing, _)) => upgraded(&existing).map_err(|e| e.to_string())?,
                        None => load_file(path, lua_source, compile_bytecode, true, holds_text(want_text), disk).map_err(|e| e.to_string())?,
                    };
                    let stamp = Known::unchecked(read.text.len() as u64);
                    let entry = kept(read, keeping);
                    if let Ok(mut entries) = self.entries.write() {
                        if keeping {
                            crate::alloc::long_lived(|| entries.insert(path.to_string(), (stamp, entry.clone(), lasting)));
                        } else {
                            entries.insert(path.to_string(), (stamp, entry.clone(), true));
                        }
                    }
                    Ok(entry)
                })
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
            return Ok(kept_read(&entry, hashed));
        }
        let file_path = std::path::Path::new(path);
        let stamp_opt = crate::files::stamp(file_path);
        crate::files::note_stamp(file_path, stamp_opt);
        let stamp = stamp_opt.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        if let Some((known, entry, home)) = self.entries.read().ok().and_then(|entries| entries.get(path).cloned()) {
            // (the file's whole stamp, not its length and modification time alone: [`Known`])
            if known.is_now(file_path, stamp) {
                crate::files::note_strict_source(file_path, known.full);
                if serves(&entry) {
                    crate::profiler::caches::hit(crate::profiler::caches::Cache::Bytecode);
                    let read = kept_read(&entry, hashed);
                    if lasting && !home {
                        let copy = kept(kept_read(&entry, false), true);
                        if let Ok(mut entries) = self.entries.write() {
                            crate::alloc::long_lived(|| entries.insert(path.to_string(), (known, copy, true)));
                        }
                    }
                    return Ok(read);
                }
                // Upgrade cached raw source with compiled standard bytecode.
                let read = upgraded(&entry)?;
                let upgraded = kept(read.clone(), true);
                if let Ok(mut entries) = self.entries.write() {
                    crate::alloc::long_lived(|| entries.insert(path.to_string(), (known, upgraded, lasting)));
                }
                return Ok(read);
            }
        }
        crate::profiler::caches::miss(crate::profiler::caches::Cache::Bytecode);
        let read = load_file(path, lua_source, compile_bytecode, true, holds_text(want_text), disk)?;
        crate::files::note_strict_source(file_path, read.stamp);
        let known = Known::of(stamp, &read);
        // (kept across runs: copied to the long-lived heap, away from the compiler's garbage)
        let entry = kept(read.clone(), true);
        if let Ok(mut entries) = self.entries.write() {
            crate::alloc::long_lived(|| entries.insert(path.to_string(), (known, entry, lasting)));
        }
        Ok(read)
    }

    fn read(&self, path: &str, compile_bytecode: bool) -> std::io::Result<(std::sync::Arc<[u8]>, Option<StoredBytes>)> {
        let disk = store::default_store();
        let read = self.read_with_store(path, compile_bytecode, true, disk.as_deref())?;
        read_bytes(path, read)
    }
}

/// For a process that runs many VMs one after another (the render service): module sources and
/// bytecode are kept between VMs ([`CompiledSources`]), and engines created afterwards load chunks
/// without compiling them to native code (`luau_codegen_compile` costs a one-shot story more than
/// it gains; the interpreter gives the same results).
pub fn reuse_compiled_modules() {
    share_compiled_modules();
    KEEPING.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The process's compiled sources alone ([`CompiledSources`]), without what a service keeps between its runs (mount
/// listings, file stamps, model plans: [`keeping_between_runs`]): a loopback run's two sides compile each module once
pub fn share_compiled_modules() {
    let _ = COMPILED.set(CompiledSources { entries: std::sync::RwLock::new(Default::default()) });
    let _ = LOADMODULE_COMPILED.set(std::sync::RwLock::new(Default::default()));
    let _ = JSON_CACHE.set(std::sync::RwLock::new(Default::default()));
    let _ = BJSON_CACHE.set(std::sync::RwLock::new(Default::default()));
}

/// The process runs many VMs one after another and keeps what their mounts read ([`reuse_compiled_modules`])
static KEEPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this process keeps mounts' listings, stamps and plans between runs (a service: [`reuse_compiled_modules`])
pub fn keeping_between_runs() -> bool {
    KEEPING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Reads and compiles `paths` into the process's compiled sources on other threads (those not
/// kept yet), while the caller goes on: what a run is expected to require.
pub fn precompile(paths: Vec<String>) {
    let Some(compiled) = COMPILED.get() else { return };
    let missing: Vec<String> = {
        let Ok(entries) = compiled.entries.read() else { return };
        paths.into_iter().filter(|path| !entries.contains_key(path)).collect()
    };
    if missing.is_empty() {
        return;
    }
    let disk = store::default_store();
    let _ = std::thread::Builder::new().name("ree-precompile".into()).spawn(move || {
        use rayon::prelude::*;
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).thread_name(|_| "ree-precompile".into()).start_handler(|_| TRANSIENT.with(|transient| transient.set(true)));
        let Ok(pool) = pool.build() else { return };
        pool.install(|| {
            missing.par_iter().for_each(|path| {
                if let Ok(read) = compiled.read_with_store(path, true, false, disk.as_deref()) {
                    if path.ends_with(".json") {
                        if let Some(bytes) = read.text.bytes() {
                            let _ = parse_bjson_cached(disk.as_deref(), &bytes);
                        }
                    }
                }
            });
        });
        if let Some(disk) = disk {
            disk.flush();
        }
    });
}

/// [`precompile`] on the thread pool, returning when every file is read and compiled (`ree serve
/// --warm`): how many were read now.
pub fn precompile_now(paths: &[String]) -> usize {
    use rayon::prelude::*;
    let Some(compiled) = COMPILED.get() else { return 0 };
    let missing: Vec<&String> = {
        let Ok(entries) = compiled.entries.read() else { return 0 };
        paths.iter().filter(|path| !entries.contains_key(*path)).collect()
    };
    let disk = store::default_store();
    let count = missing.par_iter().filter(|path| compiled.read_with_store(path, true, false, disk.as_deref()).is_ok()).count();
    if let Some(disk) = disk {
        disk.flush();
    }
    count
}

/// Drops the kept sources and bytecode of module files that changed or are gone (a changed file is
/// read and compiled again on its next require; its old entry would be kept for nothing).
pub fn forget_stale_modules() {
    if let Some(compiled) = COMPILED.get() {
        if let Ok(mut entries) = compiled.entries.write() {
            let before = entries.len();
            entries.retain(|path, (known, _, _)| {
                let file = std::path::Path::new(path);
                crate::files::stamp(file).is_some_and(|plain| known.is_now(file, plain))
            });
            crate::profiler::caches::evicted(crate::profiler::caches::Cache::Bytecode, (before - entries.len()) as u64);
        }
    }
    if let Some(loadmodule) = LOADMODULE_COMPILED.get() {
        if let Ok(mut entries) = loadmodule.write() {
            entries.retain(|path, (stamp, _)| crate::files::stamp(std::path::Path::new(path)) == Some(*stamp));
        }
    }
    if let Some(json) = JSON_CACHE.get() {
        if let Ok(mut entries) = json.write() {
            entries.retain(|path, (stamp, _)| crate::files::stamp(std::path::Path::new(path)) == Some(*stamp));
        }
    }
    if let Some(bjson) = BJSON_CACHE.get() {
        if let Ok(mut entries) = bjson.write() {
            entries.retain(|path, (stamp, _)| crate::files::stamp(std::path::Path::new(path)) == Some(*stamp));
        }
    }
    store::flush_all();
}

fn kept_loadmodule_bytecode(engine: &Engine, script: InstanceId, source: &[u8]) -> Option<StoredBytes> {
    let cache = LOADMODULE_COMPILED.get()?;
    let path = engine.state.borrow().dom.at(script).source_path().cloned()?;
    let entries = cache.read().ok()?;
    let (_, entry) = entries.get(&*path)?;
    (&*entry.0 == source).then(|| entry.1.clone())
}

fn store_loadmodule_bytecode(engine: &Engine, script: InstanceId, source: &[u8], bytecode: StoredBytes) {
    let Some(cache) = LOADMODULE_COMPILED.get() else { return };
    let Some(path) = engine.state.borrow().dom.at(script).source_path().cloned() else { return };
    let Some(stamp) = crate::files::stamp(std::path::Path::new(&*path)) else { return };
    let entry = crate::alloc::long_lived(|| std::sync::Arc::new((std::sync::Arc::from(source), bytecode)));
    if let Ok(mut entries) = cache.write() {
        crate::alloc::long_lived(|| entries.insert(path.to_string(), (stamp, entry)));
    }
}

/// The process's bytecode of `script`'s file when it was compiled from exactly `source` ([`reuse_compiled_modules`]): a
/// loopback run's client copy of a module the server had read already carries its text, not a read of its own
fn kept_bytecode(engine: &Engine, script: InstanceId, source: &[u8]) -> Option<StoredBytes> {
    let compiled = COMPILED.get()?;
    let path = engine.state.borrow().dom.at(script).source_path().cloned()?;
    let entries = compiled.entries.read().ok()?;
    let (_, entry, _) = entries.get(&*path)?;
    entry.text.is(source).then(|| entry.bytecode.clone()).flatten()
}

/// The bytecode of the text of `file` (a module's pinned file: [`crate::dom::ScriptSource::pinned_file`]), from the
/// process's kept sources or the module store, by the text's digest: an Actor's VM or a loopback run's other side
/// loads a module another VM required without the text being read
fn file_bytecode(engine: &Engine, file: &crate::files::FileText) -> Option<StoredBytes> {
    if let Some(pinned) = engine.modules.borrow().pinned_bytecode.get(file.digest()) {
        return Some(pinned.clone());
    }
    if let Some(compiled) = COMPILED.get() {
        let kept = compiled.entries.read().ok().and_then(|entries| entries.get(file.path()).map(|(_, entry, _)| entry.clone()));
        if let Some(entry) = kept {
            if let (Text::File(kept), Some(bytecode)) = (&entry.text, &entry.bytecode) {
                if kept.digest() == file.digest() && kept.len() == file.len() {
                    return Some(bytecode.clone());
                }
            }
        }
    }
    let key = store::EntryKey { kind: store::KIND_STD_BYTECODE, hash: *file.digest(), source_len: file.len() as u64 };
    store::for_engine(engine)?.get(&key)
}

/// A file's bytes, through the process's compiled sources when it keeps them ([`reuse_compiled_modules`]): a loopback
/// run's harness, which both sides load, then compiles once ([`kept_bytecode`])
pub fn read_kept(path: &str) -> std::io::Result<Vec<u8>> {
    match COMPILED.get() {
        Some(compiled) => compiled.read(path, true).map(|(bytes, _)| bytes.to_vec()),
        None => std::fs::read(path),
    }
}

/// Whether [`reuse_compiled_modules`] is on.
pub fn reusing_compiled_modules() -> bool {
    COMPILED.get().is_some()
}

/// Defers native compilation of module chunks (the native app's engine worker, which compiles
/// them while it waits for commands): loading a chunk then skips `luau_codegen_compile`, the
/// largest part of a story's first mount, and its functions run in the interpreter until
/// [`compile_deferred`] compiles the chunk (native and interpreted execution behave the same;
/// functions entered later run natively).
pub fn defer_codegen(engine: &Engine) {
    engine.modules.borrow_mut().deferred.get_or_insert_with(Default::default);
}

/// Loads this engine's module chunks without native code generation, for good (`ree record` /
/// `ree run`: compiling a game's hundreds of modules to native code cost a recording ~1.2 s of its
/// ~1.5 s module loading and its frames ran no faster; the interpreter gives the same results).
pub fn interpret_modules(engine: &Engine) {
    engine.modules.borrow_mut().interpreted = true;
}

/// Loads every chunk of this VM, from now on, without native code generation: the engine's prelude,
/// services and Vector3 as well as module chunks (a render service makes a VM per render: compiling
/// those to native code at every VM start was most of the start; the interpreter gives the same
/// results). Call before the project mounts.
pub fn interpret_all(lua: &Lua, engine: &Engine) {
    {
        let mut modules = engine.modules.borrow_mut();
        modules.interpreted = true;
        modules.interpret_all = true;
    }
    crate::scheduler::start_cold_tracking(lua, engine);
    #[cfg(feature = "jit")]
    lua.enable_jit(false);
    #[cfg(not(feature = "jit"))]
    let _ = lua;
}

/// [`interpret_all`] for an engine whose VM has not started yet: Engine.Start loads the engine's own Luau interpreted too (a
/// loopback run's server: the engine's Luau is not charged to scripts, so it changes no output)
pub fn interpret_all_from_start(engine: &Engine) {
    let mut modules = engine.modules.borrow_mut();
    modules.interpreted = true;
    modules.interpret_all = true;
}

/// Marks this engine as using on-demand tiered JIT so chunk loads leave eager mlua JIT off.
pub fn use_tiered_jit(engine: &Engine) {
    engine.modules.borrow_mut().tiered_jit = true;
}

/// Records that `globals::start` has finished loading engine boot chunks: later engine chunk loads in
/// default mode temporarily arm on-demand tiered compilation instead of eager x86-64 codegen ([`with_tiered_load`]).
pub(crate) fn finish_boot(engine: &Engine) {
    engine.modules.borrow_mut().boot_finished = true;
}

/// Sets whether newly loaded Luau protos arm for on-demand tiered native compilation.
#[cfg(feature = "jit")]
pub(crate) fn set_tiered_load(lua: &Lua, enabled: bool) -> LuaResult<()> {
    unsafe extern "C" {
        fn luau_codegen_set_tiered_load(state: *mut mlua::ffi::lua_State, enabled: std::ffi::c_int);
    }
    // SAFETY: `state` is the live Luau VM state; tiered_on_load is a plain boolean field on `global_State`.
    unsafe { lua.exec_raw::<()>((), |state| luau_codegen_set_tiered_load(state, std::ffi::c_int::from(enabled))) }
}

/// Loads a late engine Luau chunk armed for on-demand tiered compilation rather than eager x86-64 codegen
/// when the VM is running in default mode after boot (during boot, `--native`, or `interpret_all` the VM is
/// already configured so this is a direct call).
#[cfg(feature = "jit")]
pub(crate) fn with_tiered_load<T>(lua: &Lua, engine: &Engine, load: impl FnOnce() -> LuaResult<T>) -> LuaResult<T> {
    let toggle = {
        let m = engine.modules.borrow();
        m.boot_finished && !engine.options.native && !m.interpret_all
    } && unsafe { mlua::ffi::luau_codegen_supported() } != 0;
    if !toggle {
        return load();
    }
    lua.enable_jit(false);
    set_tiered_load(lua, true)?;
    let result = load();
    let restore = set_tiered_load(lua, false);
    lua.enable_jit(true);
    restore?;
    result
}

#[cfg(not(feature = "jit"))]
pub(crate) fn with_tiered_load<T>(_lua: &Lua, _engine: &Engine, load: impl FnOnce() -> LuaResult<T>) -> LuaResult<T> {
    load()
}

/// Whether [`interpret_all`] is on for this engine's VM
pub fn interprets_all(engine: &Engine) -> bool {
    engine.modules.borrow().interpret_all
}

/// Whether this engine's module chunks stay interpreted ([`interpret_modules`] or [`interpret_all`]): their Luau is what the work
/// clock counts and charges (a natively compiled chunk's instructions are not counted)
pub fn interprets_scripts(engine: &Engine) -> bool {
    engine.modules.borrow().interpreted
}

/// Compiles the oldest deferred chunk to native code; returns whether more are waiting.
pub fn compile_deferred(lua: &Lua, engine: &Engine) -> bool {
    let next = engine.modules.borrow_mut().deferred.as_mut().and_then(|queue| queue.pop_front());
    // (without feature `jit` there is no Luau native code generation: the VM interprets)
    #[cfg(not(feature = "jit"))]
    let _ = (lua, next);
    #[cfg(feature = "jit")]
    if let Some(function) = next {
        if unsafe { mlua::ffi::luau_codegen_supported() } != 0 {
            let _ = unsafe { lua.exec_raw::<()>(&function, |state| mlua::ffi::luau_codegen_compile(state, -1)) };
        }
    }
    engine.modules.borrow().deferred.as_ref().is_some_and(|queue| !queue.is_empty())
}

/// Every source file this engine has read so far (modules required, JSON modules, Source reads, TOML and YAML modules as they
/// mount).
pub fn read_files(engine: &Engine) -> rustc_hash::FxHashSet<String> {
    engine.modules.borrow().read.clone()
}

/// Notes that the engine read source file `path` ([`read_files`]). File metadata noting for
/// prepared runs happens once on the actual stamp lookup (`files::note_stamp` / `files::note`).
pub(crate) fn note_read(engine: &Engine, path: &str) {
    engine.modules.borrow_mut().read.insert(path.to_string());
}

/// The source files of every module required so far, sorted. Also flushes any newly compiled
/// modules to the persistent cross-process store (one-shot CLI runs call this before exit).
pub fn required_files(engine: &Engine) -> Vec<String> {
    store::flush_all();
    let mut files: Vec<String> = engine.modules.borrow().files.iter().cloned().collect();
    crate::sort::ord(&mut files);
    files
}

/// Buffers small module-store deltas in memory between jobs of a long-lived batch worker until
/// enough entries or bytes accumulate or [`flush_module_store`] is called before exit.
pub fn set_deferred_store_flush(defer: bool) {
    store::set_deferred_flush(defer);
}

/// Flushes every pending entry to the persistent cross-process module store unconditionally.
pub fn flush_module_store() {
    store::flush_all_now();
}

/// Roblox compiles scripts at optimization level 2 (a UI library detects O2 through debug.info).
/// Scripts see the engine's `typeof` (Vector3 for native vectors, registered table types), so
/// the compiler must not fold or fast-call the builtin.
/// Vector3.new compiles as the VM's vector constructor (a fast call), as Roblox compiles it.
/// Constants fold in the float mode that flushes subnormal results, as Roblox's script loader folds them (lua/float_mode.rs): the
/// same in every run context, so the bytecode this compiler makes (kept by [`CompiledSources`], [`Prefetch`] and a loopback run's
/// sides) serves every engine.
/// A field read through one of [`FIELD_GLOBALS`] is read each time the code runs, as a client reads it.
pub fn compiler() -> Compiler {
    // (typeof is a builtin, as in Roblox, whose client runs a script's `typeof(x)` as a fast call: the VM's builtin names ree's
    // values as ree's typeof does, raw.rs typeof_function; measured in tools/cost-parity's env rows. The compiler leaves the
    // typeof of a constant vector to the VM, which names it Vector3, rather than folding it to "vector": Luau has done so
    // since LuauCompileTypeofFold's behaviour became its only one)
    FIELD_GLOBALS.iter().fold(
        Compiler::new().set_optimization_level(2).set_vector_ctor("Vector3.new").set_vector_type("Vector3").add_mutable_global(super::float_mode::COMPILE_FLUSH),
        |compiler, name| compiler.add_mutable_global(*name),
    )
}

/// The globals whose fields a script reads each time its code runs: the global is resolved when the script loads, as other
/// globals are, but `workspace.Gravity` or `game.Players.LocalPlayer` is no import resolved with it, so it reads the value of
/// the moment, not the one the chunk loaded with (patches/luau/11-compiler-g-written.patch, "@fields:"). Measured in a playing
/// client and a server (Studio 0.747, tools/parity/probes/field_imports.luau): a field of these written through a local reads
/// the new value through the global (Workspace.DistributedGameTime, which moves every frame, Gravity, CurrentCamera.CFrame, a
/// renamed child, script.Name, game.Name, shared.X), while a chain through Enum is resolved at load (`Enum.KeyCode.A` cost a
/// client 0.7 ns a read, a local's `.A` 26). `workspace.Gravity` cost a client 32.2 ns against 30.7 for the same read through a
/// local, `game.Workspace` 42.9 against 42.8: the global's import, then the field read each time.
pub const FIELD_GLOBALS: &[&str] = &["@fields:game", "@fields:Game", "@fields:workspace", "@fields:Workspace", "@fields:script", "@fields:shared"];

/// Compiler for `--native` `debug.loadmodule`: leaves sandbox-overridden globals mutable so `setfenv`
/// sandboxes can keep `safeenv` (fastcalls, inline `pairs`/`ipairs`, native codegen without deopts)
/// while still reading live overrides for `require`, `script`, timers, `_G`, and `shared`.
pub fn loadmodule_compiler() -> Compiler {
    compiler()
        .add_mutable_global("require")
        .add_mutable_global("script")
        .add_mutable_global("delay")
        .add_mutable_global("tick")
        .add_mutable_global("time")
        .add_mutable_global("DateTime")
        .add_mutable_global("os")
        .add_mutable_global("task")
        .add_mutable_global("_G")
        .add_mutable_global("shared")
        .add_mutable_global("print")
        .add_mutable_global("warn")
        .add_mutable_global("math")
}

/// Explicit descriptor of [`engine_compiler`]'s options, hashed into both the pack ABI and kind-5 keys.
pub(crate) const ENGINE_COMPILER_OPTIONS_DESCRIPTOR: &str = "engine:opt=2;disabled=typeof;mutable=compile_flush";

/// The engine's own Luau (the prelude, services, vector3.luau), whose `Vector3` is Lune's.
pub fn engine_compiler() -> Compiler {
    Compiler::new().set_optimization_level(2).set_disabled_builtins(["typeof"]).add_mutable_global(super::float_mode::COMPILE_FLUSH)
}

/// How many times this process compiled a chunk of the engine's own Luau ([`load_engine_luau`]): once per chunk, and none
/// that the module store held ([`ENGINE_STORE_READS`])
static ENGINE_COMPILES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many chunks of the engine's own Luau this process read from the module store instead of compiling them
static ENGINE_STORE_READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// What names a chunk of the engine's own Luau in this process ([`engine_key`]): where its (compiled-in) source text
/// starts, and how long it is
type EngineKey = (usize, usize);

/// A compiled-in source text's key: its address and its length. The address alone does not tell two texts apart: a
/// text that is the start of another (a slice of it, or two constants the linker laid over each other) starts where
/// the other does, and a host's chunk then loaded as the first of them that was made ready.
fn engine_key(source: &'static str) -> EngineKey {
    (source.as_ptr() as usize, source.len())
}

/// The engine's own Luau chunks made ready so far, by their (compiled-in) source ([`EngineKey`]): the bytecode, and
/// whether it was read from the module store (not compiled by this process)
static ENGINE_BYTECODE: std::sync::Mutex<Vec<(EngineKey, StoredBytes, bool)>> = std::sync::Mutex::new(Vec::new());

/// The chunk at `key` ([`ENGINE_BYTECODE`]) and whether it came from the module store.
fn kept_engine_bytecode(key: EngineKey) -> Option<(StoredBytes, bool)> {
    ENGINE_BYTECODE
        .lock()
        .ok()
        .and_then(|kept| kept.iter().find(|(at, ..)| *at == key).map(|(_, bytecode, stored)| (bytecode.clone(), *stored)))
}

/// Keeps the chunk at `key` for the process: whether it is the one kept (the first one stays)
fn keep_engine_bytecode(key: EngineKey, bytecode: &StoredBytes, stored: bool) -> bool {
    if let Ok(mut kept) = ENGINE_BYTECODE.lock()
        && !kept.iter().any(|(at, ..)| *at == key)
    {
        crate::alloc::long_lived(|| kept.push((key, bytecode.clone(), stored)));
        return true;
    }
    false
}

/// A chunk the module store held is this process's from here on (`key`: its place in [`ENGINE_BYTECODE`])
fn keep_stored_engine_bytecode(key: EngineKey, found: &StoredBytes) {
    if keep_engine_bytecode(key, found, true) {
        ENGINE_STORE_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// What the engine's compiler makes of a probe, hashed together with the pinned Luau compiler/patch
/// identity and explicit compiler options: part of an engine chunk's key in the module store
/// ([`engine_store_key`]), so any compiler, patch, or option change invalidates cached kind-5 bytecode.
fn engine_compiler_digest() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    DIGEST.get_or_init(|| {
        // (what the engine compiler's options change: the builtin it disables, its mutable global, an import, a folded constant)
        let probe = format!(
            "local t = typeof(workspace)\nlocal f = {}\nlocal n = math.abs(-1) + 2 ^ 10\nlocal v = Vector3.new(1, 2, 3)\nreturn {{ t, f, n, v }}\n",
            super::float_mode::COMPILE_FLUSH
        );
        let mut material = Vec::with_capacity(512);
        material.extend_from_slice(store::LUAU_COMPILER_IDENTITY.as_bytes());
        material.push(0);
        material.extend_from_slice(ENGINE_COMPILER_OPTIONS_DESCRIPTOR.as_bytes());
        material.push(0);
        material.extend_from_slice(super::float_mode::COMPILE_FLUSH.as_bytes());
        material.push(u8::from(super::float_mode::supported()));
        match engine_compiler().compile(probe.as_bytes()) {
            Ok(bytecode) => material.extend_from_slice(&bytecode),
            Err(error) => material.extend_from_slice(error.to_string().as_bytes()),
        }
        store::sha256(&material)
    })
}

/// The module store's key of an engine chunk's bytecode: the chunk's text and the engine compiler's digest
/// (`compiler`: [`engine_compiler_digest`]), so the bytes it finds are the ones this build's compile would make
fn engine_store_key(source: &str, compiler: &[u8; 32]) -> store::EntryKey {
    let mut material = [0u8; 64];
    material[..32].copy_from_slice(compiler);
    material[32..].copy_from_slice(&store::sha256(source.as_bytes()));
    store::EntryKey { kind: store::KIND_ENGINE_BYTECODE, hash: store::sha256(&material), source_len: source.len() as u64 }
}

/// Outcome published to callers waiting on an in-flight engine Luau compile.
#[derive(Clone)]
enum EngineBuild {
    Done(Result<(StoredBytes, bool), String>),
    /// The compiling worker unwound before finishing; waiters retry in their own thread.
    Panicked,
}

/// Single-flight coordination for engine Luau compilation so background warm-up and foreground load
/// never compile the same static chunk twice.
type EngineSlot = std::sync::Arc<(std::sync::Mutex<Option<EngineBuild>>, std::sync::Condvar)>;
static ENGINE_INFLIGHT: std::sync::Mutex<Vec<(EngineKey, EngineSlot)>> = std::sync::Mutex::new(Vec::new());

fn remove_engine_inflight(key: EngineKey) {
    let mut inflight = ENGINE_INFLIGHT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = inflight.iter().position(|(at, _)| *at == key) {
        inflight.swap_remove(pos);
    }
}

/// Cleans up `ENGINE_INFLIGHT` and wakes all waiters even if compilation unwinds.
struct EngineInflightGuard {
    key: EngineKey,
    slot: EngineSlot,
    finished: bool,
}

impl EngineInflightGuard {
    fn complete(mut self, result: Result<(StoredBytes, bool), String>) -> Result<(StoredBytes, bool), String> {
        self.finished = true;
        remove_engine_inflight(self.key);
        let (lock, cvar) = &*self.slot;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(EngineBuild::Done(result.clone()));
        cvar.notify_all();
        result
    }
}

impl Drop for EngineInflightGuard {
    fn drop(&mut self) {
        if !self.finished {
            remove_engine_inflight(self.key);
            let (lock, cvar) = &*self.slot;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(EngineBuild::Panicked);
            cvar.notify_all();
        }
    }
}

thread_local! {
    /// The compiles of [`ENGINE_COMPILES`] this thread made
    static ENGINE_COMPILES_HERE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many chunks of the engine's own Luau this process has compiled (each once: [`load_engine_luau`]; none that it read
/// from the module store: [`engine_store_reads`])
pub fn engine_compiles() -> usize {
    ENGINE_COMPILES.load(std::sync::atomic::Ordering::Relaxed)
}

/// How many chunks of the engine's own Luau this process read from the module store, where an earlier process of this
/// build put what it compiled
pub fn engine_store_reads() -> usize {
    ENGINE_STORE_READS.load(std::sync::atomic::Ordering::Relaxed)
}

/// How many of those this thread compiled (a test's own count, whatever other threads start meanwhile)
pub fn engine_compiles_here() -> usize {
    ENGINE_COMPILES_HERE.with(std::cell::Cell::get)
}

/// [`ensure_engine_bytecode_with`] and the engine's compiler. `disk` names the module store, and is asked only for a chunk
/// this process does not keep yet: the store of the engine that first needs the chunk, where its scripts' bytecode is.
fn ensure_engine_bytecode(source: &'static str, count_here: bool, disk: impl FnOnce() -> Option<std::sync::Arc<store::Store>>) -> Result<(StoredBytes, bool), String> {
    if let Some(kept) = kept_engine_bytecode(engine_key(source)) {
        return Ok(kept);
    }
    let disk = disk();
    ensure_engine_bytecode_with(source, count_here, disk.as_deref(), |src| engine_compiler().compile(src).map_err(|e| e.to_string()))
}

/// The chunk `source`, made ready once for the process: the copy this process keeps, else the module store's (`disk`: an
/// earlier process of this build compiled it, [`engine_store_key`]), else compiled now (`compile`) and put into the store
/// for the processes after this one. Threads that ask for a chunk another is making ready wait for it.
/// Returns `(bytecode, from_store)` so each loader knows whether the exact buffer it received came from the store even if
/// another concurrent loader recovers and replaces `ENGINE_BYTECODE` first.
fn ensure_engine_bytecode_with(
    source: &'static str,
    count_here: bool,
    disk: Option<&store::Store>,
    compile: impl Fn(&'static str) -> Result<Vec<u8>, String>,
) -> Result<(StoredBytes, bool), String> {
    let key = engine_key(source);
    loop {
        if let Some(kept) = kept_engine_bytecode(key) {
            return Ok(kept);
        }
        let (slot, owner) = {
            let mut inflight = ENGINE_INFLIGHT.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(kept) = kept_engine_bytecode(key) {
                return Ok(kept);
            }
            if let Some((_, existing)) = inflight.iter().find(|(at, _)| *at == key) {
                (existing.clone(), false)
            } else {
                let created: EngineSlot = std::sync::Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
                inflight.push((key, created.clone()));
                (created, true)
            }
        };
        if owner {
            let guard = EngineInflightGuard { key, slot, finished: false };
            let store_key = disk.map(|_| engine_store_key(source, engine_compiler_digest()));
            if let Some(found) = disk.zip(store_key.as_ref()).and_then(|(disk, store_key)| disk.get(store_key)) {
                keep_stored_engine_bytecode(key, &found);
                return guard.complete(Ok((found, true)));
            }
            let result = compile(source).map(|compiled| {
                ENGINE_COMPILES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if count_here {
                    ENGINE_COMPILES_HERE.with(|count| count.set(count.get() + 1));
                }
                let bytes: std::sync::Arc<[u8]> = crate::alloc::long_lived(|| std::sync::Arc::from(compiled.as_slice()));
                if let (Some(disk), Some(store_key)) = (disk, store_key) {
                    disk.put(store_key, bytes.clone());
                }
                let bytecode = StoredBytes::owned(bytes);
                keep_engine_bytecode(key, &bytecode, false);
                (bytecode, false)
            });
            return guard.complete(result);
        } else {
            let (lock, cvar) = &*slot;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let outcome = loop {
                if let Some(res) = guard.as_ref() {
                    break res.clone();
                }
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            };
            match outcome {
                EngineBuild::Done(res) => return res,
                EngineBuild::Panicked => continue,
            }
        }
    }
}

/// Makes the engine's static Luau chunks ready ahead of `mount: start`: the ones the module store holds are read here (no
/// compile, and no pool thread woken for them), and the others compile on the thread pool while reflection loads, instead
/// of one after another on the main thread. (A process's first run on a state folder compiles them: 137 KB of Luau, 9 ms.)
/// `repo` is the coming engine's (its options'), which names its module store.
pub(crate) fn warm_engine_luau(repo: &std::path::Path, server: bool, loopback: bool) {
    if rayon::current_num_threads() <= 1 || rayon::current_thread_index().is_some() {
        return;
    }
    let mut chunks: [&'static str; 6] = [super::stubs::SERVICES, super::globals::PRELUDE, super::globals::VECTOR3, "", "", ""];
    let mut len = 3;
    if server {
        // (and the avatar rigs, which a server's character loads take: R.Rigs loads them from what this makes ready)
        chunks[len] = super::stubs::SERVER;
        chunks[len + 1] = super::stubs::RIGS_SOURCE;
        len += 2;
    }
    if loopback {
        chunks[len] = crate::loopback::remotes::LOOPBACK;
        len += 1;
    }
    let mut opened: Option<Option<std::sync::Arc<store::Store>>> = None;
    for &source in &chunks[..len] {
        let key = engine_key(source);
        if kept_engine_bytecode(key).is_some() {
            continue;
        }
        // (the store is asked for with the first chunk this process does not keep: a service's later runs ask for none)
        let disk = opened.get_or_insert_with(|| store::for_repo(repo)).clone();
        if let Some(found) = disk.as_deref().and_then(|disk| disk.get(&engine_store_key(source, engine_compiler_digest()))) {
            keep_stored_engine_bytecode(key, &found);
            continue;
        }
        rayon::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = ensure_engine_bytecode(source, false, || disk);
            }));
            // What the compiler took was this pool thread's for the one compile (its result is the long-lived heap's): it
            // goes back to the system now. Left to the allocator's purge delay, which a run sets to seconds (the `ree`
            // binary's, src/main.rs), the four threads' freed pages stayed committed to the end of a short run.
            crate::alloc::collect();
        });
    }
}

/// A chunk of the engine's own Luau (the prelude, services.luau, server.luau, vector3.luau: a compiled-in `source`) as a
/// function named `name`, in `env` when given. Its bytecode is made ready once per process ([`engine_compiler`]) and every
/// VM loads those bytes, which are what its own compile would have made (mlua compiles a text chunk with its compiler and
/// loads the bytecode the same way), so a second engine in a process (a loopback run's peer, a service's next job) compiles
/// none of it: the 137 KB of engine Luau took 8.7-9.0 ms to compile and 0.34-0.37 ms to load (docs/engine.md, Log
/// 2026-11-19). A process that compiled them puts them into the module store, and the processes after it on that state
/// folder read them there and compile none ([`ensure_engine_bytecode_with`]). Compiled bytes stay in the long-lived heap
/// (crate::alloc) for the process, the store's in its mapped pack. The store is the default repo's here; the engine's own
/// loads name theirs ([`load_engine_luau_in`]).
pub fn load_engine_luau(lua: &Lua, source: &'static str, name: &str, env: Option<LuaTable>) -> LuaResult<LuaFunction> {
    load_engine_luau_from(lua, store::default_store, source, name, env)
}

/// [`load_engine_luau`] for `engine`, whose module store holds the chunk for the processes after this one;
/// chunks loaded after boot in default mode arm for on-demand tiered compilation ([`with_tiered_load`])
/// instead of eagerly JIT-compiling every cold stub function.
pub(crate) fn load_engine_luau_in(lua: &Lua, engine: &Engine, source: &'static str, name: &str, env: Option<LuaTable>) -> LuaResult<LuaFunction> {
    with_tiered_load(lua, engine, || load_engine_luau_from(lua, || store::for_engine(engine), source, name, env))
}

/// Compiled bytecode of tiny compiled-in engine wrappers (record/run.rs Context helpers), kept in memory
/// once per process without touching the disk module store or [`ENGINE_COMPILES`].
static TINY_ENGINE_BYTECODE: std::sync::Mutex<Vec<(EngineKey, std::sync::Arc<[u8]>)>> = std::sync::Mutex::new(Vec::new());

/// Loads a tiny compiled-in engine Luau wrapper (a few lines, e.g. record/run.rs Context helpers): compiles its
/// bytecode once per process in memory and loads it armed for on-demand tiered compilation after boot
/// ([`with_tiered_load`]) instead of eager x86-64 codegen.
pub(crate) fn load_tiny_engine_luau(
    lua: &Lua,
    engine: &Engine,
    source: &'static str,
    name: &str,
    env: Option<LuaTable>,
) -> LuaResult<LuaFunction> {
    let key = engine_key(source);
    let bytecode = {
        let kept = TINY_ENGINE_BYTECODE.lock().unwrap_or_else(|e| e.into_inner());
        kept.iter().find(|(at, _)| *at == key).map(|(_, bytes)| bytes.clone())
    };
    let bytecode = match bytecode {
        Some(bytes) => bytes,
        None => {
            let compiled = engine_compiler().compile(source).map_err(|error| LuaError::runtime(error.to_string()))?;
            let bytes: std::sync::Arc<[u8]> = crate::alloc::long_lived(|| std::sync::Arc::from(compiled.as_slice()));
            let mut kept = TINY_ENGINE_BYTECODE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, existing)) = kept.iter().find(|(at, _)| *at == key) {
                existing.clone()
            } else {
                crate::alloc::long_lived(|| kept.push((key, bytes.clone())));
                bytes
            }
        }
    };
    with_tiered_load(lua, engine, || {
        let chunk = lua.load(&*bytecode).set_mode(mlua::chunk::ChunkMode::Binary).set_name(name);
        match env {
            Some(env) => chunk.set_environment(env).into_function(),
            None => chunk.into_function(),
        }
    })
}

fn load_engine_luau_from(
    lua: &Lua,
    disk: impl FnOnce() -> Option<std::sync::Arc<store::Store>>,
    source: &'static str,
    name: &str,
    env: Option<LuaTable>,
) -> LuaResult<LuaFunction> {
    let (bytecode, from_store) = ensure_engine_bytecode(source, true, disk).map_err(LuaError::runtime)?;
    let load = |bytecode: &[u8], env: Option<LuaTable>| {
        let chunk = lua.load(bytecode).set_mode(mlua::chunk::ChunkMode::Binary).set_name(name);
        match env {
            Some(env) => chunk.set_environment(env).into_function(),
            None => chunk.into_function(),
        }
    };
    match load(&bytecode, env.clone()) {
        Ok(function) => Ok(function),
        // Bytes the module store held that do not load are not the engine's failure: recover with a fresh
        // compile (or reuse the fresh compile another concurrent loader just installed) instead of failing.
        Err(_) if from_store => {
            let compiled = recompile_engine_bytecode(source).map_err(LuaError::runtime)?;
            load(&compiled, env)
        }
        Err(error) => Err(error),
    }
}

/// Compiles `source` now and keeps the result in place of what the process kept for it ([`load_engine_luau`]: the module
/// store's bytes did not load). If another concurrent loader already replaced the corrupt stored entry with freshly
/// compiled bytecode, returns that fresh entry directly so both loaders recover without compiling twice.
fn recompile_engine_bytecode(source: &'static str) -> Result<StoredBytes, String> {
    static RECOMPILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = RECOMPILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let key = engine_key(source);
    if let Some((fresh, false)) = kept_engine_bytecode(key) {
        return Ok(fresh);
    }
    let compiled = engine_compiler().compile(source).map_err(|error| error.to_string())?;
    ENGINE_COMPILES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let bytecode = StoredBytes::owned(crate::alloc::long_lived(|| std::sync::Arc::from(compiled.as_slice())));
    if let Ok(mut kept) = ENGINE_BYTECODE.lock() {
        kept.retain(|(at, ..)| *at != key);
        crate::alloc::long_lived(|| kept.push((key, bytecode.clone(), false)));
    }
    Ok(bytecode)
}

/// Determinism patch for vide's `values()` (modules.luau DeterministicSource): its output order
/// followed table iteration over address-keyed scopes; scopes are put in creation order.
pub fn deterministic_source<'a>(chunk_name: &str, source: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
    if !chunk_name.ends_with(".vide.values") {
        return source.into();
    }
    let find = |haystack: &[u8], needle: &[u8], from: usize| -> Option<usize> {
        haystack.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|p| p + from)
    };
    let looped = b"for _, scope in scopes do";
    let create = b"scopes[v] = {";
    let (Some(loop_at), Some(create_at)) = (find(source, looped, 0), find(source, create, 0)) else {
        return source.into();
    };
    if find(source, looped, loop_at + 1).is_some() || find(source, create, create_at + 1).is_some() {
        return source.into();
    }
    let sorted: &[u8] = b"local __rur_sorted = {} for _, __rur_scope in scopes do table.insert(__rur_sorted, __rur_scope) end table.sort(__rur_sorted, function(a, b) return a.__rur_order < b.__rur_order end) for _, scope in __rur_sorted do";
    let mut patched = Vec::with_capacity(source.len() + 400);
    patched.extend_from_slice(&source[..loop_at]);
    patched.extend_from_slice(sorted);
    patched.extend_from_slice(&source[loop_at + looped.len()..]);
    let create_at = find(&patched, create, 0).unwrap();
    let mut result = Vec::with_capacity(patched.len() + 200);
    result.extend_from_slice(b"local __rur_order_count = 0 local function __rur_next_order() __rur_order_count += 1 return __rur_order_count end ");
    result.extend_from_slice(&patched[..create_at]);
    result.extend_from_slice(b"scopes[v] = { __rur_order = __rur_next_order(),");
    result.extend_from_slice(&patched[create_at + create.len()..]);
    result.into()
}

/// The environment a script of the main VM runs in ([`environment_in`]).
pub fn environment(lua: &Lua, engine: &Rc<Engine>, script: InstanceId) -> LuaResult<LuaTable> {
    environment_in(lua, engine, script, Vm::Game)
}

/// Clones a loaded top-level chunk template into a fresh closure bound to `env`, reusing the
/// immutable `Proto` and its already-compiled native machine code without re-loading or re-JITing.
fn clone_with_env(lua: &Lua, template: &LuaFunction, env: &LuaTable) -> LuaResult<LuaFunction> {
    // SAFETY: `template` (slot 1) is a Luau function (0 upvalues) and `env` (slot 2) is a Lua table.
    // `lua_clonefunction` pushes a fresh LClosure sharing `Proto`, `lua_setfenv` binds `env`
    // without clearing `env->safeenv`, and slot 1 is replaced with the cloned closure as the sole result.
    unsafe {
        lua.exec_raw::<LuaFunction>((template, env), |state| {
            mlua::ffi::lua_rawcheckstack(state, 2);
            mlua::ffi::lua_clonefunction(state, -2);
            mlua::ffi::lua_pushvalue(state, -2);
            mlua::ffi::lua_setfenv(state, -2);
            mlua::ffi::lua_replace(state, -3);
            mlua::ffi::lua_pop(state, 1);
        })
    }
}

/// What a script environment's metatable answers getmetatable with (measured, a 0.747 playing client and a server:
/// tools/parity/probes/script_env.luau)
pub const LOCKED_METATABLE: &str = "The metatable is locked";

/// A metatable for the script environments of a VM: `__index` the globals (`shared`: the Studio VM's own, lua/vms.rs
/// studio_globals), locked, and for another VM than the game's its key ([`super::builtins::VM_FIELD`]: lua/vms.rs to_lua), read only.
pub fn environment_metatable(lua: &Lua, shared: &LuaTable, vm: Vm) -> LuaResult<LuaTable> {
    let meta = lua.create_table_with_capacity(0, 3)?;
    meta.raw_set("__index", shared)?;
    meta.raw_set("__metatable", LOCKED_METATABLE)?;
    if vm != Vm::Game {
        meta.raw_set(super::builtins::VM_FIELD.to_str().expect("ascii"), super::vms::to_lua(vm))?;
    }
    meta.set_readonly(true);
    Ok(meta)
}

/// [`environment`] for a script of the VM `vm`, as a client makes one (measured, a 0.747 playing client and a server:
/// tools/parity/probes/script_env.luau): a table of its own holding `_G`, `script` and `shared` (`next` visits them in that order),
/// under a metatable the VM's environments share, whose `__index` is the globals (one `require` there for every script, which finds
/// the calling script: lua/builtins.rs require_function) and whose `__metatable` locks it: getmetatable answers "The metatable is
/// locked" and setmetatable raises "cannot change a protected metatable". An Actor's VM and the Studio VM have a `_G` and a `shared`
/// of their own (a value one sets, the game's scripts do not see, nor it theirs); the Studio VM's environments read its own `math`
/// and `Random` first (lua/vms.rs studio_globals).
pub fn environment_in(lua: &Lua, engine: &Rc<Engine>, script: InstanceId, vm: Vm) -> LuaResult<LuaTable> {
    environment_with(lua, engine, script, vm, false)
}

/// The registry field holding the metatable of the harness's own environments in the game's VM ([`environment_with`])
const PRIVATE_ENV_META: &str = "ree.private_env_meta";

/// Whether `env` is one of the harness's own environments ([`environment_with`]'s `private`: the one metatable registered for them)
pub(crate) fn is_harness_env(lua: &Lua, env: &LuaTable) -> bool {
    env.metatable().is_some_and(|meta| lua.named_registry_value::<Option<LuaTable>>(PRIVATE_ENV_META).ok().flatten().is_some_and(|own| own == meta))
}

/// [`environment_in`], for the harness's own copy of a module of its tree when `private` ([`private_realm`]): the same table, under
/// a metatable of its own that reads the same and is locked the same (no script can tell it apart, nor make one), by which the
/// scripts' require knows the harness's own code (lua/vms.rs meta_realm, lua/builtins.rs push_caller)
pub(crate) fn environment_with(lua: &Lua, engine: &Rc<Engine>, script: InstanceId, vm: Vm, private: bool) -> LuaResult<LuaTable> {
    // An interpreted script's environment is safe, as Roblox makes every script's: builtins take the VM's
    // fast calls and ipairs / pairs loops run inline (getfenv / setfenv end it, as there). Native code would
    // inline them with its own arithmetic (vector.magnitude in doubles), which Studio's interpreted scripts
    // do not, so a VM that compiles modules natively keeps the environment unsafe unless `--native` asks for
    // Roblox's native execution.
    let safe = engine.options.native || engine.modules.borrow().interpreted || cfg!(not(feature = "jit"));
    let (globals, meta, shared) = {
        let shared_globals = engine.lua.borrow().shared.clone().expect("shared globals");
        match vm {
            Vm::Game if private => {
                // (made once a VM, kept in its registry: LuaRefs stays as it was)
                let meta = match lua.named_registry_value::<Option<LuaTable>>(PRIVATE_ENV_META)? {
                    Some(meta) => meta,
                    None => {
                        let meta = environment_metatable(lua, &shared_globals, Vm::Game)?;
                        // (the one metatable the harness's own code is known by: lua/vms.rs meta_realm)
                        super::vms::register_realm(lua, &meta, (Vm::Game, true))?;
                        lua.set_named_registry_value(PRIVATE_ENV_META, &meta)?;
                        // (and under the private marker, which getfenv's and setfenv's check reads with no string key: a script's
                        // call of either is charged nothing more than the VM's own, lua/builtins.rs install_environment_guard)
                        // SAFETY: the marker and the metatable are pushed as the arguments and stored in the registry
                        unsafe {
                            lua.exec_raw::<()>(&meta, |state| {
                                mlua::ffi::lua_pushlightuserdata(state, private_marker());
                                mlua::ffi::lua_insert(state, -2);
                                mlua::ffi::lua_rawset(state, mlua::ffi::LUA_REGISTRYINDEX);
                            })?;
                        }
                        meta
                    }
                };
                (shared_globals.raw_get::<LuaValue>("_G")?, meta, shared_globals.raw_get::<LuaValue>("shared")?)
            }
            Vm::Game => {
                let meta = engine.lua.borrow().env_meta.clone();
                let meta = match meta {
                    Some(meta) => meta,
                    None => {
                        let meta = environment_metatable(lua, &shared_globals, Vm::Game)?;
                        engine.game_env_meta.set(meta.to_pointer());
                        engine.lua.borrow_mut().env_meta = Some(meta.clone());
                        meta
                    }
                };
                (shared_globals.raw_get::<LuaValue>("_G")?, meta, shared_globals.raw_get::<LuaValue>("shared")?)
            }
            vm => {
                let found = engine.lua.borrow().vm_envs.get(&vm).cloned();
                let (globals, shared, meta) = match found {
                    Some(found) => found,
                    None => {
                        let read = if vm == Vm::Studio { super::vms::studio_globals(lua, engine, &shared_globals)? } else { shared_globals.clone() };
                        let made = (lua.create_table()?, lua.create_table()?, environment_metatable(lua, &read, vm)?);
                        // (the one metatable whose VM a require, a thread's VM and an Actor's checks believe: lua/vms.rs meta_realm)
                        super::vms::register_realm(lua, &made.2, (vm, false))?;
                        engine.lua.borrow_mut().vm_envs.insert(vm, made.clone());
                        engine.split_vms.set(true);
                        match vm {
                            Vm::Studio => engine.has_studio_vm.set(true),
                            Vm::Actor(_) => engine.has_actor_vm.set(true),
                            Vm::Game => {}
                        }
                        made
                    }
                };
                (LuaValue::Table(globals), meta, LuaValue::Table(shared))
            }
        }
    };
    let script_val = instance_value(lua, engine, script)?;
    // SAFETY: the four values are pushed as the arguments; the new table takes three of them as its fields and the fourth as its
    // metatable, and is left as the one result
    unsafe {
        lua.exec_raw::<LuaTable>((globals, script_val, shared, meta), move |state| {
            use mlua::ffi;
            ffi::lua_rawcheckstack(state, 2);
            // (stack: -4 _G, -3 script, -2 shared, -1 metatable)
            ffi::lua_createtable(state, 0, 3);
            ffi::lua_pushvalue(state, -5);
            ffi::lua_rawsetfield(state, -2, c"_G".as_ptr());
            ffi::lua_pushvalue(state, -4);
            ffi::lua_rawsetfield(state, -2, c"script".as_ptr());
            ffi::lua_pushvalue(state, -3);
            ffi::lua_rawsetfield(state, -2, c"shared".as_ptr());
            ffi::lua_pushvalue(state, -2);
            ffi::lua_setmetatable(state, -2);
            if safe {
                ffi::lua_setsafeenv(state, -1, 1);
            }
            ffi::lua_replace(state, -5);
            ffi::lua_pop(state, 3);
        })
    }
}

/// Modules.Compile: the chunk of a script's source in its own environment, named by its full name.
pub fn compile(lua: &Lua, engine: &Rc<Engine>, script: InstanceId, source: &[u8]) -> LuaResult<LuaFunction> {
    compile_in(lua, engine, script, source, Vm::Game)
}

/// Pure straight-line data modules (no functions, loops, or `--!native`) execute every bytecode
/// instruction at most once, so skipping native x86-64 codegen avoids ~0.8 ms/module of compile
/// overhead with zero runtime loss.
fn should_jit_chunk(source: &[u8]) -> bool {
    let has = |needle: &[u8]| source.windows(needle.len()).any(|window| window == needle);
    has(b"function") || has(b"for") || has(b"while") || has(b"repeat") || has(b"--!native")
}

/// Compiles a ModuleScript for `debug.loadmodule`. Under `--native` it compiles with mutable sandbox globals, marks
/// the chunk for safe-sandbox `setfenv` preservation and keeps the loaded `Proto` (and its native machine code) per
/// `(script, source, full_name)`, so a repeated load clones the closure into a fresh environment instead of loading
/// and compiling it again. Without `--native` every load is a module's chunk loaded afresh in its own environment
/// ([`compile_in`]), as before: a shared template resolves its imports once, against an environment without the
/// script's `script` and `require`, so each of their reads became a run-time lookup the work clock charges
/// ([`crate::cost::LUAU_SLOW_IMPORT`]: 20,000 `script` reads cost a loaded module 214 us against a required one's 56).
///
/// `vm` is the calling code's (lua/vms.rs): the function's environment is that VM's. Only the game VM's loads share a template (a
/// template's imports are the shared globals', and the Studio VM reads its own `math` and `Random`).
pub fn compile_for_loadmodule(lua: &Lua, engine: &Rc<Engine>, script: InstanceId, source: &[u8], vm: Vm) -> LuaResult<LuaFunction> {
    if !engine.options.native || vm != Vm::Game {
        return compile_in_with(lua, engine, script, ChunkText::Bytes(source), None, None, vm, false, false);
    }
    let env = environment_in(lua, engine, script, Vm::Game)?;
    let name = engine.state.borrow().dom.full_name(&engine.reflection, script);
    if crate::profiler::active() {
        let path = engine.state.borrow().dom.at(script).source_path().map(|path| path.to_string());
        crate::profiler::source_loaded(&name, path.as_deref(), &std::rc::Rc::from(source));
    }
    let source = deterministic_source(&name, source);
    let cached_template = engine
        .modules
        .borrow()
        .loadmodule_templates
        .get(&script)
        .and_then(|(cached_src, cached_name, template)| {
            (cached_src.as_ref() == &*source && cached_name == &name).then(|| template.clone())
        });
    if let Some(template) = cached_template {
        return clone_with_env(lua, &template, &env);
    }

    let cached = engine
        .modules
        .borrow()
        .loadmodule_bytecode
        .get(&script)
        .and_then(|(cached_src, cached_bc)| (cached_src.as_ref() == &*source).then(|| cached_bc.clone()));
    let bytecode = match cached {
        Some(bc) => Some(bc),
        None => {
            let from_kept = matches!(&source, std::borrow::Cow::Borrowed(_))
                .then(|| kept_loadmodule_bytecode(engine, script, &source))
                .flatten();
            if let Some(bc) = from_kept {
                engine.modules.borrow_mut().loadmodule_bytecode.insert(script, (Rc::from(&*source), bc.clone()));
                Some(bc)
            } else {
                let disk = store::for_engine(engine);
                let disk_key = store::key_for(store::KIND_LOADMODULE_BYTECODE, &*source);
                if let Some(bc) = disk.as_deref().and_then(|s| s.get(&disk_key)) {
                    crate::profiler::caches::hit(crate::profiler::caches::Cache::Bytecode);
                    if matches!(&source, std::borrow::Cow::Borrowed(_)) {
                        store_loadmodule_bytecode(engine, script, &source, bc.clone());
                    }
                    engine.modules.borrow_mut().loadmodule_bytecode.insert(script, (Rc::from(&*source), bc.clone()));
                    Some(bc)
                } else if is_batch_frozen() && matches!(&source, std::borrow::Cow::Borrowed(_)) {
                    let key = engine
                        .state
                        .borrow()
                        .dom
                        .at(script)
                        .source_path()
                        .map(|p| p.to_string());
                    let compiled = if let Some(path_key) = key {
                        let flight = LOADMODULE_FLIGHT.get_or_init(SingleFlight::new);
                        flight
                            .run(&path_key, || {
                                if let Some(existing) = kept_loadmodule_bytecode(engine, script, &source) {
                                    return Ok(existing);
                                }
                                let bc = loadmodule_compiler().compile(&*source).map_err(|e| e.to_string())?;
                                let arc: std::sync::Arc<[u8]> = std::sync::Arc::from(bc.into_boxed_slice());
                                if let Some(s) = disk.as_deref() {
                                    s.put(disk_key, arc.clone());
                                }
                                let stored = StoredBytes::owned(arc);
                                store_loadmodule_bytecode(engine, script, &source, stored.clone());
                                Ok(stored)
                            })
                            .ok()
                    } else {
                        loadmodule_compiler().compile(&*source).ok().map(StoredBytes::from_vec)
                    };
                    match compiled {
                        Some(bc) => {
                            engine.modules.borrow_mut().loadmodule_bytecode.insert(script, (Rc::from(&*source), bc.clone()));
                            Some(bc)
                        }
                        None => None,
                    }
                } else {
                    engine.modules.borrow_mut().text_compiles += 1;
                    match loadmodule_compiler().compile(&*source) {
                        Ok(bc) => {
                            let arc: std::sync::Arc<[u8]> = std::sync::Arc::from(bc.into_boxed_slice());
                            if let Some(s) = disk.as_deref() {
                                s.put(disk_key, arc.clone());
                            }
                            let stored = StoredBytes::owned(arc);
                            if matches!(&source, std::borrow::Cow::Borrowed(_)) {
                                store_loadmodule_bytecode(engine, script, &source, stored.clone());
                            }
                            engine.modules.borrow_mut().loadmodule_bytecode.insert(script, (Rc::from(&*source), stored.clone()));
                            Some(stored)
                        }
                        Err(_) => None,
                    }
                }
            }
        }
    };

    // The template is loaded against the shared globals (no `script`/`require` keys: the loadmodule compiler keeps
    // those and the other sandbox-overridden globals mutable, so they are never imports) so `luau_load` resolves the
    // library imports without baking per-script globals or keeping any caller's environment in the template cache.
    let template_env = engine.lua.borrow().shared.clone().expect("shared globals");
    let tiered = engine.modules.borrow().tiered_jit;
    let skip_jit = !tiered && !should_jit_chunk(&source);
    let load_template = |chunk: LuaChunk| {
        if skip_jit {
            #[cfg(feature = "jit")]
            let was_interpreted = engine.modules.borrow().interpret_all;
            #[cfg(feature = "jit")]
            lua.enable_jit(false);
            let loaded = crate::timing::time("modules: compile + load", || {
                chunk.set_name(format!("={name}")).set_environment(template_env.clone()).into_function()
            });
            #[cfg(feature = "jit")]
            if !was_interpreted {
                lua.enable_jit(true);
            }
            loaded
        } else {
            load(lua, engine, chunk.set_name(format!("={name}")).set_environment(template_env.clone()))
        }
    };
    let text = || lua.load(&*source).set_mode(mlua::chunk::ChunkMode::Text).set_compiler(loadmodule_compiler());
    let template = match &bytecode {
        Some(bytecode) => match load_template(lua.load(&**bytecode).set_mode(mlua::chunk::ChunkMode::Binary)) {
            Ok(template) => template,
            Err(_) => {
                // (bytecode kept from an earlier compile that does not load: see compile_in)
                forget_unloadable(engine, script);
                load_template(text())?
            }
        },
        None => load_template(text())?,
    };
    crate::cost::set_safe_sandbox(lua, &template)?;
    engine
        .modules
        .borrow_mut()
        .loadmodule_templates
        .insert(script, (Rc::from(&*source), name, template.clone()));
    clone_with_env(lua, &template, &env)
}

/// [`compile`] for a script of the VM `vm`.
pub fn compile_in(lua: &Lua, engine: &Rc<Engine>, script: InstanceId, source: &[u8], vm: Vm) -> LuaResult<LuaFunction> {
    compile_in_with(lua, engine, script, ChunkText::Bytes(source), None, None, vm, false, true)
}

/// What a source text's compiles are matched by ([`ChunkKey`]): `hash` when the text's read gave it ([`FileRead`]), else the
/// hash the process keeps with the text of `script`'s file when that is this text ([`kept_text_hash`]: an Actor's VM, a
/// loopback run's other side), else taken from the text now ([`text_hash`])
fn chunk_key(engine: &Engine, script: InstanceId, vm: Vm, source: &[u8], hash: Option<u64>) -> ChunkKey {
    let hash = hash.or_else(|| kept_text_hash(engine, script, source)).unwrap_or_else(|| text_hash(source));
    (vm, source.len(), hash)
}

/// The hash kept with the text of `script`'s file ([`Kept`]), when `source` is that text: the same allocation, or equal bytes
fn kept_text_hash(engine: &Engine, script: InstanceId, source: &[u8]) -> Option<u64> {
    let compiled = COMPILED.get()?;
    let path = engine.state.borrow().dom.at(script).source_path().cloned()?;
    let entry = compiled.entries.read().ok()?.get(&*path)?.1.clone();
    entry.text.is(source).then(|| kept_hash(&entry))
}

/// A chunk's source text for a compile: bytes, or a file's text that is read only when the compile needs it (a module
/// whose bytecode is at hand and loads needs none of it)
pub(crate) enum ChunkText<'a> {
    Bytes(&'a [u8]),
    File(&'a crate::files::FileText),
}

impl ChunkText<'_> {
    /// The text's bytes: a file's are the text its bytecode was compiled from, held or read now and checked against
    /// that content's digest. None when the file cannot be read or was written since ([`crate::files::FileText::bytes`]):
    /// what it holds now is another text, and is never compiled or listed as this one.
    fn bytes(&self) -> Option<std::borrow::Cow<'_, [u8]>> {
        match self {
            ChunkText::Bytes(bytes) => Some(std::borrow::Cow::Borrowed(bytes)),
            ChunkText::File(file) => file.bytes().map(|bytes| std::borrow::Cow::Borrowed(&**bytes)),
        }
    }
}

/// The name of the first chunk the VM compiled from this source text, while that chunk lives (see [`compile_in_with`])
fn first_chunk_name(engine: &Engine, key: &ChunkKey) -> Option<Rc<str>> {
    let (slot, name) = engine.modules.borrow().chunk_names.get(key).cloned()?;
    let firsts = engine.lua.borrow().chunk_firsts.clone()?;
    matches!(firsts.raw_get::<LuaValue>(slot), Ok(LuaValue::Function(_))).then_some(name)
}

/// Keeps `chunk`, named `name`, as the first chunk of its source text (held weakly: [`super::LuaRefs::chunk_firsts`])
fn remember_first_chunk(lua: &Lua, engine: &Engine, key: ChunkKey, chunk: &LuaFunction, name: &str) -> LuaResult<()> {
    let firsts = engine.lua.borrow().chunk_firsts.clone();
    let firsts = match firsts {
        Some(firsts) => firsts,
        None => {
            let firsts = lua.create_table()?;
            let meta = lua.create_table()?;
            meta.raw_set("__mode", "v")?;
            firsts.set_metatable(Some(meta))?;
            engine.lua.borrow_mut().chunk_firsts = Some(firsts.clone());
            firsts
        }
    };
    let mut modules = engine.modules.borrow_mut();
    let slot = match modules.chunk_names.get(&key) {
        Some(&(slot, _)) => slot,
        None => modules.chunk_names.len() as i64 + 1,
    };
    modules.chunk_names.insert(key, (slot, Rc::from(name)));
    drop(modules);
    firsts.raw_set(slot, chunk)
}

/// A script's chunk (`share`: a script's or a module's, not `debug.loadmodule`'s), named by the script's full name as Roblox names
/// it, unless the VM compiled the same source text before and that first chunk still lives: then it carries that chunk's name
/// (its errors, tracebacks and `debug.info(f, "s")` read it). A client keeps the first chunk it compiles from each text, holding
/// it only weakly, and compiles a later script of that text from it: so a module or a script (LocalScript, Script) whose source
/// equals an earlier one's is named as the earlier one was when it compiled, until a collection finds that chunk unreferenced
/// (a chunk the earlier script's code still holds, or that is still running, keeps it), however many other texts compile between.
/// A source that does not compile names no chunk; `loadstring`'s and `debug.loadmodule`'s chunks are their own, and an Actor's VM
/// keeps its own. Measured, a 0.747 playing client and a server: tools/parity/probes/chunknames.luau, require_errors.luau.
#[allow(clippy::too_many_arguments)]
fn compile_in_with(
    lua: &Lua,
    engine: &Rc<Engine>,
    script: InstanceId,
    raw_source: ChunkText,
    precompiled: Option<StoredBytes>,
    hash: Option<u64>,
    vm: Vm,
    private: bool,
    share: bool,
) -> LuaResult<LuaFunction> {
    let key = share.then(|| match &raw_source {
        ChunkText::Bytes(source) => chunk_key(engine, script, vm, source, hash),
        // (a file's text is matched by its length and the hash its read took, or its digest's: nothing is read)
        ChunkText::File(file) => (vm, file.len(), hash.unwrap_or_else(|| digest_hash(file.digest()))),
    });
    let first = key.as_ref().and_then(|key| first_chunk_name(engine, key));
    let (name, source_path) = {
        let state = engine.state.borrow();
        (state.dom.full_name(&engine.reflection, script), state.dom.at(script).source_path().cloned())
    };
    let chunk_name = format!("={}", first.as_deref().unwrap_or(&name));
    let compiled = compile_named(lua, engine, script, raw_source, precompiled, vm, private, &name, source_path, &chunk_name);
    if let (Some(key), None, Ok(chunk)) = (key, &first, &compiled) {
        remember_first_chunk(lua, engine, key, chunk, &name)?;
    }
    compiled
}

/// [`compile_in_with`]'s chunk of the script `name` (its own full name), named `chunk_name`
#[allow(clippy::too_many_arguments)]
fn compile_named(
    lua: &Lua,
    engine: &Rc<Engine>,
    script: InstanceId,
    raw_source: ChunkText,
    mut precompiled: Option<StoredBytes>,
    vm: Vm,
    private: bool,
    name: &str,
    source_path: Option<Rc<str>>,
    chunk_name: &str,
) -> LuaResult<LuaFunction> {
    let env = environment_with(lua, engine, script, vm, private)?;
    let is_vide_values = name.ends_with(".vide.values");
    // A file's module whose bytecode is at hand loads from it, its text unread: nothing below needs the text unless a
    // profile lists it, the module is patched (`.vide.values`) or the bytecode does not load (then it is forgotten and
    // the text is read and compiled, as for any bytecode kept from earlier). A profile lists the text the bytecode was
    // compiled from or none: a file written since then no longer holds it, and the module loads unlisted.
    if let (ChunkText::File(file), Some(bytecode), false) = (&raw_source, &precompiled, is_vide_values) {
        if !crate::profiler::active() || file.bytes().is_none() {
            if let Ok(function) = load_bytecode(lua, engine, bytecode, chunk_name, &env) {
                return Ok(function);
            }
            forget_unloadable(engine, script);
            precompiled = None;
        }
    }
    let Some(raw_source) = raw_source.bytes() else {
        return Err(LuaError::runtime(format!("{name}: its source file cannot be read, or was written after it was required")));
    };
    let raw_source: &[u8] = &raw_source;
    // (a profile's annotated listing reads the chunk's source: profiler.rs)
    if crate::profiler::active() {
        crate::profiler::source_loaded(&name, source_path.as_deref(), &std::rc::Rc::from(raw_source));
    }
    if is_vide_values {
        if let Some(ref path) = source_path {
            if let Some(bc) = PATCHED_BYTECODE
                .get()
                .and_then(|map| map.read().ok())
                .and_then(|map| map.get(&**path).and_then(|(cached_raw, bc)| (&**cached_raw == raw_source).then(|| bc.clone())))
            {
                let chunk = lua.load(&*bc).set_mode(mlua::chunk::ChunkMode::Binary).set_name(chunk_name).set_environment(env.clone());
                if let Ok(function) = load(lua, engine, chunk) {
                    return Ok(function);
                }
                forget_unloadable(engine, script);
            }
        }
    }
    let source = if is_vide_values { deterministic_source(&name, raw_source) } else { std::borrow::Cow::Borrowed(raw_source) };
    let patched = matches!(&source, std::borrow::Cow::Owned(_));
    let bytecode = if !patched && precompiled.is_some() {
        precompiled
    } else {
        let cached = engine
            .modules
            .borrow()
            .bytecode
            .get(&script)
            .and_then(|(cached_src, cached_bc)| (cached_src.as_ref() == &*source).then(|| cached_bc.clone()));
        match cached {
            Some(bc) => Some(bc),
            None => {
                let from_kept = (!patched).then(|| kept_bytecode(engine, script, &source)).flatten();
                if let Some(bc) = from_kept {
                    engine.modules.borrow_mut().bytecode.insert(script, (Rc::from(&*source), bc.clone()));
                    Some(bc)
                } else {
                    let disk = store::for_engine(engine);
                    let disk_key = store::key_for(store::KIND_STD_BYTECODE, &*source);
                    if let Some(bc) = disk.as_deref().and_then(|s| s.get(&disk_key)) {
                        crate::profiler::caches::hit(crate::profiler::caches::Cache::Bytecode);
                        if patched && keeping_between_runs() {
                            if let Some(ref path) = source_path {
                                let cache = PATCHED_BYTECODE.get_or_init(|| crate::alloc::long_lived(Default::default));
                                if let Ok(mut map) = cache.write() {
                                    let raw_arc: std::sync::Arc<[u8]> = crate::alloc::long_lived(|| std::sync::Arc::from(raw_source));
                                    crate::alloc::long_lived(|| map.insert(path.to_string(), (raw_arc, bc.clone())));
                                }
                            }
                        }
                        engine.modules.borrow_mut().bytecode.insert(script, (Rc::from(&*source), bc.clone()));
                        Some(bc)
                    } else {
                        engine.modules.borrow_mut().text_compiles += 1;
                        match compiler().compile(&*source) {
                            Ok(bc) => {
                                let arc: std::sync::Arc<[u8]> = std::sync::Arc::from(bc.into_boxed_slice());
                                if let Some(s) = disk.as_deref() {
                                    s.put(disk_key, arc.clone());
                                }
                                let stored = StoredBytes::owned(arc);
                                if patched && keeping_between_runs() {
                                    if let Some(ref path) = source_path {
                                        let cache = PATCHED_BYTECODE.get_or_init(|| crate::alloc::long_lived(Default::default));
                                        if let Ok(mut map) = cache.write() {
                                            let raw_arc: std::sync::Arc<[u8]> = crate::alloc::long_lived(|| std::sync::Arc::from(raw_source));
                                            crate::alloc::long_lived(|| map.insert(path.to_string(), (raw_arc, stored.clone())));
                                        }
                                    }
                                }
                                engine.modules.borrow_mut().bytecode.insert(script, (Rc::from(&*source), stored.clone()));
                                Some(stored)
                            }
                            Err(_) => None,
                        }
                    }
                }
            }
        }
    };
    // A script's chunk is its full name as Roblox names it: error positions, tracebacks and debug.info(f, "s") read
    // `ReplicatedStorage.Module:3:`, not Luau's `[string "ReplicatedStorage.Module"]:3:` for an unmarked name
    // (measured in a playing client, Studio 0.744: tools/parity/probes/chunknames.luau). The source is always text, as
    // Roblox compiles it: left to guess, mlua takes text whose first byte is below 9 for bytecode, and a zero first byte
    // then fails to load with an error whose text is only the chunk name.
    let text = || lua.load(&*source).set_mode(mlua::chunk::ChunkMode::Text).set_compiler(compiler()).set_name(chunk_name).set_environment(env.clone());
    match &bytecode {
        Some(bytecode) => {
            load_bytecode(lua, engine, bytecode, chunk_name, &env).or_else(|_| {
                // Bytecode compiled earlier (kept by this process, or read from the module store) that does not load is
                // not the script's error: compile the source again, so a script fails only for its own reasons
                forget_unloadable(engine, script);
                engine.modules.borrow_mut().text_compiles += 1;
                load(lua, engine, text())
            })
        }
        None => load(lua, engine, text()),
    }
}

unsafe extern "C-unwind" {
    /// The VM's lazy loader (vendor/luau0-src/luau/VM/include/lua.h): `luau_load`'s result, but every function other than
    /// the main one is built on its first call, from the bytecode at `data`. The VM takes `owner` whatever the outcome
    /// and calls `release(owner)` when no unbuilt function of the chunk is left: when the last is built or collected,
    /// which may be before the call returns (a chunk of one function, bytecode the VM loads whole, a failed load) and
    /// is at the latest when the VM closes. `data` must stay valid and unchanged until then.
    fn luau_loadlazy(
        state: *mut mlua::ffi::lua_State,
        chunkname: *const std::ffi::c_char,
        data: *const std::ffi::c_char,
        size: usize,
        env: std::ffi::c_int,
        owner: *mut std::ffi::c_void,
        release: Option<unsafe extern "C" fn(owner: *mut std::ffi::c_void)>,
    ) -> std::ffi::c_int;
}

/// The bytecode a lazily loaded chunk's unbuilt functions are built from: held for the VM, which hands it back
/// ([`release_lazy_backing`]) when no unbuilt function is left. The bytes are the module store's mapped file or a
/// block of the process's own ([`StoredBytes`]): neither moves while a handle is held, and this is one.
struct LazyBacking(StoredBytes);

/// The lazily loaded chunks' bytecode buffers the process's VMs hold now ([`lazy_backings`])
static LAZY_BACKINGS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

thread_local! {
    /// Those this thread's VMs took, less those they let go of ([`lazy_backings_here`]): a VM takes and releases its
    /// buffers on the thread that runs it
    static LAZY_BACKINGS_HERE: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

/// The lazily loaded chunks' bytecode buffers this thread's VMs hold now. A test counts here: the process's count
/// ([`lazy_backings`]) moves with every other thread's VMs, whichever tests run beside it.
pub fn lazy_backings_here() -> isize {
    LAZY_BACKINGS_HERE.with(std::cell::Cell::get)
}

impl Drop for LazyBacking {
    fn drop(&mut self) {
        LAZY_BACKINGS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        // (a VM closed while its thread ends: the thread's count is gone with it)
        let _ = LAZY_BACKINGS_HERE.try_with(|count| count.set(count.get() - 1));
    }
}

/// How many bytecode buffers the process's VMs hold for lazily loaded chunks that still have unbuilt functions. Each is
/// released when its chunk's last unbuilt function is built or collected, and all of a VM's when the VM closes.
pub fn lazy_backings() -> usize {
    LAZY_BACKINGS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The VM's call when a lazily loaded chunk needs its bytecode no more: drops the handle [`load_lazy`] gave it.
unsafe extern "C" fn release_lazy_backing(owner: *mut std::ffi::c_void) {
    drop(unsafe { Box::from_raw(owner as *mut LazyBacking) });
}

/// Loads `bytecode` as the chunk `chunk_name` in the environment `env`, as loading it whole does, but builds only its
/// main function now: each other function is built from the bytecode when it is first called (`luau_loadlazy`), so the
/// functions a run never calls cost a stub each, not their constants, instructions and debug tables.
///
/// The VM reads the bytecode again whenever it builds a function, so the bytes must outlive every unbuilt function.
/// They do without the caller's care: the VM itself holds a handle of them (a [`StoredBytes`] clone, which keeps the
/// mapped file or the block alive and in place) from this call until it reports that no unbuilt function is left, and
/// a VM that closes reports that for every chunk it still held. No reference of the caller's is needed afterwards,
/// and none can be dropped too early.
///
/// What a script sees is the same as after a whole load: a function's value, upvalues, environment (`getfenv`,
/// `setfenv`), errors, tracebacks, line numbers and `debug.info` are those of its built form, and it is built before
/// its first instruction runs. Not the same: the work clock of a VM that counts its scripts' Luau (each first call
/// runs one more instruction, and a function's first frame is not armed for cold misses), and a profile, which lists
/// no lazily built function. [`lazy_chunks`] keeps such VMs on whole loads.
pub(crate) fn load_lazy(lua: &Lua, bytecode: &StoredBytes, chunk_name: &str, env: &LuaTable) -> LuaResult<LuaFunction> {
    let name = std::ffi::CString::new(chunk_name).map_err(LuaError::external)?;
    LAZY_BACKINGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    LAZY_BACKINGS_HERE.with(|count| count.set(count.get() + 1));
    let owner = Box::into_raw(Box::new(LazyBacking(bytecode.clone())));
    // (the handle's own view of the bytes: they stay where they are while the VM holds it)
    let (data, size) = unsafe { ((*owner).0.as_slice().as_ptr(), (*owner).0.as_slice().len()) };
    let mut taken = false;
    let taken_by_vm = &mut taken;
    let loaded = unsafe {
        lua.exec_raw::<LuaFunction>(env, move |state| {
            *taken_by_vm = true;
            // (the stack: the environment. The call leaves the function there, or a message, as luau_load does.)
            let status = luau_loadlazy(state, name.as_ptr(), data.cast(), size, -1, owner.cast(), Some(release_lazy_backing));
            if status != 0 {
                mlua::ffi::lua_error(state);
            }
            mlua::ffi::lua_remove(state, -2);
        })
    };
    if !taken {
        // (the VM never got the handle: the call did not start)
        drop(unsafe { Box::from_raw(owner) });
    }
    loaded
}

/// What `REE_LAZY_LOAD` says of lazy loading for every engine of the process: `1` on wherever a VM can take it, `0` off
fn lazy_override() -> Option<bool> {
    static OVERRIDE: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    *OVERRIDE.get_or_init(|| match std::env::var("REE_LAZY_LOAD").as_deref() {
        Ok("1") => Some(true),
        Ok("0") => Some(false),
        _ => None,
    })
}

/// Turns lazy loading of this engine's file-backed modules on or off ([`lazy_chunks`]), over the mode's own choice and
/// `REE_LAZY_LOAD`. A VM that cannot take lazily built functions stays on whole loads either way.
pub fn set_lazy_chunks(engine: &Engine, lazy: bool) {
    engine.modules.borrow_mut().lazy = Some(lazy);
}

/// Whether this engine's modules load their stored bytecode lazily ([`load_lazy`]).
///
/// Only a VM whose chunks stay interpreted or compile to native code function by function (`--native`'s tiered JIT)
/// can: compiling a whole chunk to native code at once (mlua's own, or the deferred queue's) would compile the stubs
/// of its unbuilt functions. And never under a profile, which would list none of the functions built later: the
/// profiling suite's, the time and allocation profiles that came before it (luau_profile.rs), or a boundary profile.
///
/// Among those, by default only a VM that does not count its scripts' Luau: `--native`. In the default mode the work
/// clock counts every instruction a script runs, and a lazily built function runs one more at its first call (the
/// stub's) and its first frame is not armed for cold misses, so a script's virtual time, and with it what a run prints,
/// would move. There lazy loading is on only when asked for ([`set_lazy_chunks`], `REE_LAZY_LOAD=1`).
pub fn lazy_chunks(engine: &Engine) -> bool {
    let modules = engine.modules.borrow();
    if !(modules.tiered_jit || modules.interpreted) || modules.deferred.is_some() && !modules.interpreted || profiled() {
        return false;
    }
    modules.lazy.or_else(lazy_override).unwrap_or(!modules.interpreted)
}

/// Whether any profile samples this thread's VMs now: the profiling suite's (crate::profiler), a time or allocation
/// profile of the older kind (crate::luau_profile) or a boundary profile (crate::boundary)
fn profiled() -> bool {
    crate::profiler::active() || crate::luau_profile::active_here() || crate::boundary::active()
}

/// Loads a module's stored bytecode as the chunk `chunk_name` in `env`: lazily where this engine's VM takes lazily
/// built functions ([`lazy_chunks`]), else whole ([`load`]).
fn load_bytecode(lua: &Lua, engine: &Rc<Engine>, bytecode: &StoredBytes, chunk_name: &str, env: &LuaTable) -> LuaResult<LuaFunction> {
    if lazy_chunks(engine) {
        return crate::timing::time("modules: compile + load", || load_lazy(lua, bytecode, chunk_name, env));
    }
    let chunk = lua.load(&**bytecode).set_mode(mlua::chunk::ChunkMode::Binary).set_name(chunk_name).set_environment(env.clone());
    load(lua, engine, chunk)
}

/// Test hook: keeps `bytecode` as `script`'s compiled source, as a prefetch, the process's kept sources or the module store
/// hand bytecode over.
#[cfg(test)]
pub(crate) fn keep_bytecode(engine: &Engine, script: InstanceId, bytecode: Vec<u8>) {
    let source = source_rc(engine, script).expect("a source").into_rc();
    engine.modules.borrow_mut().bytecode.insert(script, (source, StoredBytes::from_vec(bytecode)));
}

/// Drops the bytecode kept for `script` (this engine's and the process's, by its file) after it failed to load, so it is
/// compiled from its source again.
fn forget_unloadable(engine: &Engine, script: InstanceId) {
    engine.modules.borrow_mut().forget_bytecode(script);
    let pinned = engine.state.borrow().dom.at(script).pinned_file().map(|file| *file.digest());
    if let Some(digest) = pinned {
        engine.modules.borrow_mut().pinned_bytecode.remove(&digest);
    }
    let Some(path) = engine.state.borrow().dom.at(script).source_path().cloned() else { return };
    if let Some(compiled) = COMPILED.get() {
        if let Ok(mut entries) = compiled.entries.write() {
            entries.remove(&*path);
        }
    }
    if let Some(compiled) = LOADMODULE_COMPILED.get() {
        if let Ok(mut entries) = compiled.write() {
            entries.remove(&*path);
        }
    }
    if let Some(patched) = PATCHED_BYTECODE.get() {
        if let Ok(mut entries) = patched.write() {
            entries.remove(&*path);
        }
    }
}

/// Loads a script's chunk as this engine's VM runs scripts: interpreted, or compiled to native code now or later
/// ([`defer_codegen`], [`interpret_modules`]). A module's chunk ([`compile_in`]) and loadstring's (loading.rs).
pub fn load(lua: &Lua, engine: &Rc<Engine>, chunk: LuaChunk) -> LuaResult<LuaFunction> {
    let (deferred, interpreted, interpret_all, tiered_jit) = {
        let modules = engine.modules.borrow();
        (modules.deferred.is_some(), modules.interpreted, modules.interpret_all, modules.tiered_jit)
    };
    if tiered_jit || (!deferred && !interpreted) {
        return crate::timing::time("modules: compile + load", || chunk.into_function());
    }
    #[cfg(feature = "jit")]
    lua.enable_jit(false);
    let function = crate::timing::time("modules: compile + load", || chunk.into_function());
    #[cfg(feature = "jit")]
    if !interpret_all {
        lua.enable_jit(true);
    }
    #[cfg(not(feature = "jit"))]
    let _ = (lua, interpret_all);
    if interpreted {
        return function;
    }
    if let (Ok(function), Some(queue)) = (&function, engine.modules.borrow_mut().deferred.as_mut()) {
        queue.push_back(function.clone());
    }
    function
}

/// Gives `module` another source before anything requires it (a stand-in for a module a run
/// cannot have, e.g. one that needs the whole client); an error once it was required.
pub fn replace_source(engine: &Engine, module: InstanceId, source: &[u8]) -> Result<(), String> {
    if engine.modules.borrow().records.keys().any(|&(_, required, _)| required == module) {
        return Err(format!("{} was already required", engine.state.borrow().dom.full_name(&engine.reflection, module)));
    }
    engine.modules.borrow_mut().forget_bytecode(module);
    let mut state = engine.state.borrow_mut();
    let instance = state.dom.at_mut(module);
    instance.set_source(Some(Rc::from(source)));
    instance.set_source_path(None);
    Ok(())
}

/// A script's source text, shared with what holds it and not copied: the instance's own text (`Local`), or the text of its
/// file as a require read and pinned it (`Shared`, the process's kept read). It reads as the bytes it holds.
#[derive(Clone)]
pub enum SourceText {
    Local(Rc<[u8]>),
    Shared(std::sync::Arc<[u8]>),
}

impl std::ops::Deref for SourceText {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            SourceText::Local(bytes) => bytes,
            SourceText::Shared(bytes) => bytes,
        }
    }
}

impl SourceText {
    /// The text as an `Rc` of its own: the instance's, or a copy of the shared text
    pub fn into_rc(self) -> Rc<[u8]> {
        match self {
            SourceText::Local(bytes) => bytes,
            SourceText::Shared(bytes) => Rc::from(&*bytes),
        }
    }
}

/// A script's source text, shared and not copied ([`SourceText`]): the text it holds in memory, the text a require pinned,
/// its file under the mounted roots (read once, then held in memory; a JSON file's is the Luau Rojo writes for it:
/// [`json_source`]), else its Source property.
/// When `compile_bytecode` is false, reading from disk skips eager standard-`require` bytecode compilation.
pub fn source_rc_opts(engine: &Engine, module: InstanceId, compile_bytecode: bool) -> Option<SourceText> {
    let (source, pinned, lost, path, json) = {
        let state = engine.state.borrow();
        let instance = state.dom.at(module);
        let pinned = instance.pinned_source().cloned();
        (instance.source().cloned(), pinned, instance.pinned_file().is_some_and(|file| file.is_lost()), instance.source_path().cloned(), instance.has(flags::JSON_MODULE))
    };
    if let Some(source) = source {
        return Some(SourceText::Local(source));
    }
    if let Some(pinned) = pinned {
        return Some(SourceText::Shared(pinned));
    }
    if lost {
        // (a require pinned the file unread and the file was written since: the text the module runs is gone, and what
        // the file holds now is another text. It is not read in its place: [`source_lost`])
        if engine.modules.borrow_mut().lost_sources.insert(module) {
            let name = engine.state.borrow().dom.full_name(&engine.reflection, module);
            engine.warn(format!("{name}: {SOURCE_LOST}"));
        }
        return None;
    }
    if let (true, Some(path)) = (json, &path) {
        // (one Rojo refuses has none: [`json_refused`])
        return json_source(engine, module, path).ok().map(SourceText::Local);
    }
    if let Some(path) = path {
        note_read(engine, &path);
        if let Ok((bytes, bytecode)) = crate::timing::time("modules: read sources", || read_file_opts(engine, &path, compile_bytecode)) {
            let source: Rc<[u8]> = Rc::from(&*bytes);
            engine.state.borrow_mut().dom.at_mut(module).set_source(Some(source.clone()));
            if let Some(bytecode) = bytecode {
                engine.modules.borrow_mut().bytecode.insert(module, (source.clone(), bytecode));
            }
            return Some(SourceText::Local(source));
        }
    }
    match engine.state.borrow().dom.raw_get(module, K::Source as NameId) {
        Some(Value::String(source)) => Some(SourceText::Local(Rc::from(source.as_bytes()))),
        _ => None,
    }
}

pub fn source_rc(engine: &Engine, module: InstanceId) -> Option<SourceText> {
    source_rc_opts(engine, module, true)
}

/// What a script whose pinned file no longer holds its text says ([`source_lost`])
pub const SOURCE_LOST: &str = "its source file was written after the module was required, and the text the module was loaded from cannot be read any more";

/// Whether `module`'s source text is lost: a batch's require pinned its file unread (the module loaded from stored
/// bytecode: [`Text`]), and by the time the text was asked for the file could not be read or held another content. A
/// batch runs on files that stay as they are, so this is a file written during one; the text is then not replaced by
/// what the file holds now (a `Source` read raises instead, and nothing lists or compiles the other text as this
/// module's).
pub fn source_lost(engine: &Engine, module: InstanceId) -> bool {
    let state = engine.state.borrow();
    let instance = state.dom.at(module);
    instance.source().is_none() && instance.pinned_source().is_none() && instance.pinned_file().is_some_and(|file| file.is_lost())
}

/// A script's source text: its file under the mounted roots (read once), else its Source property.
pub fn source_of(engine: &Engine, module: InstanceId) -> Option<Vec<u8>> {
    {
        let state = engine.state.borrow();
        let instance = state.dom.at(module);
        if let Some(source) = instance.source() {
            return Some(source.to_vec());
        }
        if let Some(pinned) = instance.pinned_source() {
            return Some(pinned.to_vec());
        }
    }
    source_rc(engine, module).map(|source| source.to_vec())
}

/// A script's Source as code allowed to read it reads it, shared and not copied: the text [`source_rc`] finds (its own,
/// the one a require pinned, its file's, a JSON module's generated Luau, the stored property), None for a script with no
/// text (it reads as ""), or the error such a read raises: [`SOURCE_LOST`] after the script's full name when its pinned
/// file no longer holds its text, a refused JSON module's require error ([`json_refused`]). The Source getter
/// (services/mod.rs) and a harness's `Context.ReadSource` (record/run.rs) read through this one function.
pub fn read_source(engine: &Engine, module: InstanceId) -> Result<Option<SourceText>, String> {
    if let Some(text) = source_rc(engine, module) {
        return Ok(Some(text));
    }
    // (never another text in place of the one the module was loaded from: [`source_lost`])
    if source_lost(engine, module) {
        return Err(format!("{}: {SOURCE_LOST}", engine.state.borrow().dom.full_name(&engine.reflection, module)));
    }
    match json_refused(engine, module) {
        Some(refused) => Err(refused),
        None => Ok(None),
    }
}

/// Lists `path` among the files this run's modules came from ([`required_files`]).
pub fn note_required(engine: &Engine, path: &str) {
    engine.modules.borrow_mut().files.insert(path.to_string());
}

/// Parses a JSON module's file once per engine (and across workers when `share_compiled_modules` is active).
pub fn parse_json(engine: &Engine, path: &str) -> Result<std::sync::Arc<serde_json::Value>, String> {
    if let Some(cached) = engine.modules.borrow().json_cache.get(path).cloned() {
        return Ok(cached);
    }
    note_read(engine, path);
    if let Some(global_cache) = JSON_CACHE.get() {
        if is_batch_frozen() {
            if let Some(found) = global_cache.read().ok().and_then(|entries| entries.get(path).map(|(_, value)| value.clone())) {
                crate::files::note(std::path::Path::new(path));
                engine.modules.borrow_mut().json_cache.insert(path.to_string(), found.clone());
                return Ok(found);
            }
            let value = read_file_opts(engine, path, false)
                .map(|(bytes, _)| bytes)
                .map_err(|error| error.to_string())
                .and_then(|bytes| crate::project::data_files::read_json(&bytes))?;
            let cached = crate::alloc::long_lived(|| std::sync::Arc::new(value));
            let stamp = crate::files::Stamp { len: 0, modified: 0, directory: false };
            if let Ok(mut entries) = global_cache.write() {
                crate::alloc::long_lived(|| entries.insert(path.to_string(), (stamp, cached.clone())));
            }
            engine.modules.borrow_mut().json_cache.insert(path.to_string(), cached.clone());
            return Ok(cached);
        }
        let file_path = std::path::Path::new(path);
        let stamp_opt = crate::files::stamp(file_path);
        if let Some(stamp) = stamp_opt {
            if let Some(found) = global_cache.read().ok().and_then(|entries| {
                entries.get(path).and_then(|(known, value)| (*known == stamp).then(|| value.clone()))
            }) {
                crate::files::note_stamp(file_path, stamp_opt);
                engine.modules.borrow_mut().json_cache.insert(path.to_string(), found.clone());
                return Ok(found);
            }
            let value = read_file_opts(engine, path, false)
                .map(|(bytes, _)| bytes)
                .map_err(|error| error.to_string())
                .and_then(|bytes| crate::project::data_files::read_json(&bytes))?;
            let cached = crate::alloc::long_lived(|| std::sync::Arc::new(value));
            if let Ok(mut entries) = global_cache.write() {
                crate::alloc::long_lived(|| entries.insert(path.to_string(), (stamp, cached.clone())));
            }
            engine.modules.borrow_mut().json_cache.insert(path.to_string(), cached.clone());
            return Ok(cached);
        }
    }
    let value = read_file_opts(engine, path, false)
        .map(|(bytes, _)| bytes)
        .map_err(|error| error.to_string())
        .and_then(|bytes| crate::project::data_files::read_json(&bytes))?;
    let cached = std::sync::Arc::new(value);
    engine.modules.borrow_mut().json_cache.insert(path.to_string(), cached.clone());
    Ok(cached)
}

/// Parses a JSON module into compact binary JSON once per engine, process, and across processes
/// via the content-addressed mmap store.
pub(crate) fn parse_bjson(engine: &Engine, path: &str) -> Result<StoredBytes, String> {
    if let Some(cached) = engine.modules.borrow().bjson_cache.get(path).cloned() {
        return Ok(cached);
    }
    note_read(engine, path);
    let disk = store::for_engine(engine);
    if let Some(global_cache) = BJSON_CACHE.get() {
        if is_batch_frozen() || !keeping_between_runs() {
            if let Some(found) = global_cache.read().ok().and_then(|entries| entries.get(path).map(|(_, value)| value.clone())) {
                crate::files::note(std::path::Path::new(path));
                engine.modules.borrow_mut().bjson_cache.insert(path.to_string(), found.clone());
                return Ok(found);
            }
            let bytes = read_file_opts(engine, path, false).map(|(b, _)| b).map_err(|error| error.to_string())?;
            let bjson = parse_bjson_cached(disk.as_deref(), &bytes)?;
            let stamp = crate::files::Stamp { len: bytes.len() as u64, modified: 0, directory: false };
            if let Ok(mut entries) = global_cache.write() {
                if keeping_between_runs() {
                    crate::alloc::long_lived(|| entries.insert(path.to_string(), (stamp, bjson.clone())));
                } else {
                    entries.insert(path.to_string(), (stamp, bjson.clone()));
                }
            }
            engine.modules.borrow_mut().bjson_cache.insert(path.to_string(), bjson.clone());
            return Ok(bjson);
        }
        let file_path = std::path::Path::new(path);
        let stamp_opt = crate::files::stamp(file_path);
        if let Some(stamp) = stamp_opt {
            if let Some(found) = global_cache.read().ok().and_then(|entries| {
                entries.get(path).and_then(|(known, value)| (*known == stamp).then(|| value.clone()))
            }) {
                crate::files::note_stamp(file_path, stamp_opt);
                engine.modules.borrow_mut().bjson_cache.insert(path.to_string(), found.clone());
                return Ok(found);
            }
            let bytes = read_file_opts(engine, path, false).map(|(b, _)| b).map_err(|error| error.to_string())?;
            let bjson = parse_bjson_cached(disk.as_deref(), &bytes)?;
            if let Ok(mut entries) = global_cache.write() {
                crate::alloc::long_lived(|| entries.insert(path.to_string(), (stamp, bjson.clone())));
            }
            engine.modules.borrow_mut().bjson_cache.insert(path.to_string(), bjson.clone());
            return Ok(bjson);
        }
    }
    let bytes = read_file_opts(engine, path, false).map(|(b, _)| b).map_err(|error| error.to_string())?;
    let bjson = parse_bjson_cached(disk.as_deref(), &bytes)?;
    engine.modules.borrow_mut().bjson_cache.insert(path.to_string(), bjson.clone());
    Ok(bjson)
}

/// Converts a parsed JSON value into a fresh Luau value (no shared mutable tables between calls).
pub fn json_to_lua(lua: &Lua, value: &serde_json::Value) -> Result<LuaValue, String> {
    store::serde_json_to_lua(lua, value)
}

/// Returns `(function, cleanup)` for `debug.loadmodule` on a JSON module, reusing one loaded
/// template closure per `(module, path, full_name, payload)` and cloning it into a fresh per-load
/// environment via `lua_clonefunction` + `lua_setfenv` instead of reloading bytecode and closures
/// on every call.
pub(crate) fn load_json_loadmodule(
    lua: &Lua,
    engine: &Rc<Engine>,
    module: InstanceId,
    path: &Rc<str>,
    vm: Vm,
) -> LuaResult<Result<(LuaFunction, LuaFunction), String>> {
    let name = engine.state.borrow().dom.full_name(&engine.reflection, module);
    let bjson = match parse_bjson(engine, path) {
        Ok(value) => value,
        Err(message) if message == JSON_RUNS_SOURCE => {
            let source = match json_source_instead(engine, module, path) {
                Ok(source) => source,
                Err(message) => return Ok(Err(invalid_json_module(&name, &message))),
            };
            return Ok(match compile_for_loadmodule(lua, engine, module, &source, vm) {
                Ok(function) => Ok((function, noop_cleanup(lua, engine)?)),
                Err(error) => Err(crate::scheduler::error_message(&error)),
            });
        }
        Err(message) => return Ok(Err(invalid_json_module(&name, &message))),
    };
    let bjson_ptr = bjson.ptr_id();
    let cached_template = engine
        .modules
        .borrow()
        .json_loadmodule_templates
        .get(&module)
        .and_then(|(cached_path, cached_name, cached_ptr, template)| {
            (cached_path == path && cached_name == &name && *cached_ptr == bjson_ptr).then(|| template.clone())
        });
    let env = environment_in(lua, engine, module, vm)?;
    let function = match cached_template {
        Some(template) => clone_with_env(lua, &template, &env)?,
        None => {
            let payload = bjson.clone();
            let decode = lua.create_function(move |lua, ()| store::bjson_to_lua(lua, &payload).map_err(LuaError::runtime))?;
            let template_env = engine.lua.borrow().shared.clone().expect("shared globals");
            let template = wrap_json_loadmodule(lua, engine, &name, decode, template_env)?;
            engine
                .modules
                .borrow_mut()
                .json_loadmodule_templates
                .insert(module, (path.clone(), name, bjson_ptr, template.clone()));
            clone_with_env(lua, &template, &env)?
        }
    };
    let cleanup = noop_cleanup(lua, engine)?;
    Ok(Ok((function, cleanup)))
}

/// Loads the tiny precompiled JSON module wrapper with the module's `={name}` chunk name (`debug.info(fn, "s")`) and
/// per-load environment. Under `--native` it skips JIT codegen (avoiding thousands of redundant machine-code compiles
/// for data-only JSON modules); otherwise it loads as every module chunk does ([`load`]), so a VM that compiles or
/// defers native code still runs it as before.
pub fn wrap_json_loadmodule(lua: &Lua, engine: &Rc<Engine>, name: &str, decode: LuaFunction, env: LuaTable) -> LuaResult<LuaFunction> {
    if !engine.options.native {
        let chunk = lua.load(json_wrapper_bytecode()).set_mode(mlua::chunk::ChunkMode::Binary).set_name(format!("={name}")).set_environment(env);
        return load(lua, engine, chunk)?.call(decode);
    }
    #[cfg(feature = "jit")]
    let keep_jit_off = {
        let m = engine.modules.borrow();
        m.interpret_all || m.tiered_jit
    };
    #[cfg(feature = "jit")]
    lua.enable_jit(false);
    let factory = crate::timing::time("modules: compile + load", || {
        lua.load(json_wrapper_bytecode())
            .set_mode(mlua::chunk::ChunkMode::Binary)
            .set_name(format!("={name}"))
            .set_environment(env)
            .into_function()
    });
    #[cfg(feature = "jit")]
    if !keep_jit_off {
        lua.enable_jit(true);
    }
    factory?.call(decode)
}

/// Single stateless no-op cleanup function shared across `debug.loadmodule` calls in this VM.
pub fn noop_cleanup(lua: &Lua, engine: &Engine) -> LuaResult<LuaFunction> {
    if let Some(cleanup) = engine.modules.borrow().noop_cleanup.clone() {
        return Ok(cleanup);
    }
    let cleanup = lua.create_function(|_, _: LuaMultiValue| Ok(()))?;
    engine.modules.borrow_mut().noop_cleanup = Some(cleanup.clone());
    Ok(cleanup)
}

/// Compiled bytecode for the tiny wrapper chunk `debug.loadmodule` returns for JSON modules (compiled once per process).
pub fn json_wrapper_bytecode() -> &'static [u8] {
    static WRAPPER: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    WRAPPER.get_or_init(|| {
        crate::alloc::long_lived(|| {
            compiler()
                .compile("local Decode = ...\nreturn function()\n\treturn Decode()\nend")
                .expect("json wrapper bytecode")
        })
    })
}

/// The error a require of a JSON module that does not read raises: the reason `rojo build` refuses it
pub(crate) fn invalid_json_module(name: &str, reason: &str) -> String {
    format!("{name}: invalid JSON module (File contains malformed JSON: {reason}; Rojo refuses the build)")
}

/// A JSON module's source: what `rojo build` writes for the value the module's require gives, whichever of the two is asked
/// for first. It is made when something reads it, and the module keeps it from then on, as a script keeps its file's text.
fn json_source(engine: &Engine, module: InstanceId, path: &str) -> Result<Rc<[u8]>, String> {
    let value = match parse_bjson(engine, path) {
        Ok(value) => value,
        Err(message) if message == JSON_RUNS_SOURCE => return json_source_instead(engine, module, path),
        Err(message) => return Err(message),
    };
    let source: Rc<[u8]> = Rc::from(crate::project::data_files::json_source(store::bjson_to_json(&value))?.into_bytes());
    engine.state.borrow_mut().dom.at_mut(module).set_source(Some(source.clone()));
    Ok(source)
}

/// Why `module` has no source: it is a JSON module Rojo refuses, or whose file does not read. A read of its Source raises
/// what its require raises.
pub(crate) fn json_refused(engine: &Engine, module: InstanceId) -> Option<String> {
    let (name, path) = {
        let state = engine.state.borrow();
        let instance = state.dom.at(module);
        let path = instance.source_path().filter(|_| instance.has(flags::JSON_MODULE) && instance.source().is_none())?.clone();
        (state.dom.full_name(&engine.reflection, module), path)
    };
    json_source(engine, module, &path).err().map(|message| invalid_json_module(&name, &message))
}

/// The source Rojo writes for a JSON module that runs it ([`JSON_RUNS_SOURCE`]), which the module keeps from now on: its
/// Source, and no longer a JSON module
fn json_source_instead(engine: &Engine, module: InstanceId, path: &str) -> Result<Rc<[u8]>, String> {
    let bytes = read_file_opts(engine, path, false).map(|(bytes, _)| bytes).map_err(|error| error.to_string())?;
    let source: Rc<[u8]> = Rc::from(crate::project::data_files::json_module_source(&bytes)?.into_bytes());
    let mut state = engine.state.borrow_mut();
    let instance = state.dom.at_mut(module);
    instance.set_source(Some(source.clone()));
    instance.set_flag(flags::JSON_MODULE, false);
    Ok(source)
}

/// A JSON module's value (Rojo `.json`): the file decoded, a new value each time.
pub fn decode_json(lua: &Lua, engine: &Engine, path: &str) -> Result<LuaValue, String> {
    let bjson = parse_bjson(engine, path)?;
    store::bjson_to_lua(lua, &bjson)
}

fn error_result(lua: &Lua, message: String, level: i64) -> LuaResult<LuaMultiValue> {
    Ok(LuaMultiValue::from_iter([
        LuaValue::Integer(1),
        LuaValue::String(lua.create_string(message)?),
        LuaValue::Integer(level as _),
    ]))
}

/// Zero-allocation fast path for cached `require(path)` in `builtins.rs`: walks raw bytes under one DOM borrow
/// and returns `Some(module)` only when every traversed node is already materialized, the target is a `ModuleScript`,
/// and it is not harness-owned. Any error, lazy node, or harness-owned module returns `None` so the slow path runs.
#[inline]
pub(crate) fn resolve_path_cached(engine: &Engine, path: &[u8], caller: Option<InstanceId>) -> Option<InstanceId> {
    // Invalid bytes must go through resolve_path's lossy conversion, even on a cache hit.
    std::str::from_utf8(path).ok()?;
    let sep = path.iter().position(|&b| b == b'/' || b == b'\\');
    let first = match sep {
        Some(idx) => &path[..idx],
        None => path,
    };
    let module_script = engine.reflection.k(crate::reflection::KClass::ModuleScript)?;
    let state = engine.state.borrow();
    let dom = &state.dom;
    let (mut current, rest) = if first == b"." || first == b".." {
        sep?;
        let start = dom.at(caller?).parent?;
        (start, path)
    } else {
        let alias = first.strip_prefix(b"@")?;
        let start = if alias.eq_ignore_ascii_case(b"self") {
            caller?
        } else if alias.eq_ignore_ascii_case(b"game") {
            engine.world().game
        } else {
            return None;
        };
        (start, &path[first.len()..])
    };
    for comp in rest.split(|&b| b == b'/' || b == b'\\') {
        if comp.is_empty() || comp == b"." {
            continue;
        }
        if comp == b".." {
            current = dom.at(current).parent?;
        } else {
            if dom.at(current).has(flags::LAZY_PENDING) {
                return None;
            }
            current = dom.find_child(current, comp)?;
        }
    }
    let inst = dom.at(current);
    if inst.class == module_script && !dom.harness_owned(current) {
        Some(current)
    } else {
        None
    }
}

/// Resolves a require-by-string path from the requiring script (`caller`: the calling Luau function's environment's `script`,
/// None when that is no Instance), as a client does (measured, a 0.747 playing client and a server:
/// tools/parity/probes/script_env.luau). `./` starts at the script's parent and `../` there too, its own `..` then going up once
/// more; `@self` starts at the script and `@game` at the DataModel (an alias is named in any case; any other raises, in lower
/// case). Each further component is a child by its exact name (no file extension dropped), `..` a parent, and `.` or an empty
/// component nothing; a backslash separates as `/` does. A `..` that finds no parent raises naming the component before it, or
/// the requiring context when there is none. Without a script the requiring context is a place of its own, with no parent and no
/// children: `@self` ends there (None), as no module. What the path ends at must be a ModuleScript (require_begin).
fn resolve_path(engine: &Rc<Engine>, path: &[u8], caller: Option<InstanceId>) -> Result<Option<InstanceId>, String> {
    let text = String::from_utf8_lossy(path);
    let fail = |reason: String| format!("error requiring \"{text}\": {reason}");
    let parent_of = |id: Option<InstanceId>| id.and_then(|id| engine.state.borrow().dom.at(id).parent);
    const NO_CONTEXT_PARENT: &str = "could not get parent of requiring context";
    let sep = text.find(['/', '\\']);
    let first = match sep {
        Some(idx) => &text[..idx],
        None => &*text,
    };
    // (where the path starts, and its components from there: a `./` or `../` path's own first component included)
    let (mut current, components) = if first == "." || first == ".." {
        if sep.is_none() {
            return Err(fail(PREFIX.into()));
        }
        let Some(start) = parent_of(caller) else { return Err(fail(NO_CONTEXT_PARENT.into())) };
        (Some(start), &*text)
    } else if let Some(alias) = first.strip_prefix('@') {
        let start = if alias.eq_ignore_ascii_case("self") {
            caller
        } else if alias.eq_ignore_ascii_case("game") {
            Some(engine.world().game)
        } else {
            return Err(fail(format!("@{} is not a valid alias", alias.to_lowercase())));
        };
        (start, &text[first.len()..])
    } else {
        return Err(fail(PREFIX.into()));
    };
    let mut previous: Option<&str> = None;
    for component in components.split(['/', '\\']) {
        if component == "." || component.is_empty() {
            continue;
        }
        if component == ".." {
            current = Some(parent_of(current).ok_or_else(|| match previous {
                Some(previous) => fail(format!("could not get parent of component \"{previous}\"")),
                None => fail(NO_CONTEXT_PARENT.into()),
            })?);
        } else {
            let found = current.and_then(|node| {
                materialize(engine, node);
                engine.state.borrow().dom.find_child(node, component.as_bytes())
            });
            current = Some(found.ok_or_else(|| fail(format!("could not resolve child component \"{component}\"")))?);
        }
        previous = Some(component);
    }
    Ok(current)
}

/// What a path that starts with no prefix raises after its `error requiring "<path>": `
const PREFIX: &str = "require path must start with a valid prefix: ./, ../, or @";

fn thread_key(thread: &LuaThread) -> usize {
    thread.to_pointer() as usize
}

/// The value a require's `Vm` (prelude.luau Require's, the scripts' require's: lua/builtins.rs) is for the harness's own code in
/// the game's VM: a light userdata at this static's address, which no script can make. The runner requires the harness with it
/// (record/run.rs begin_run_as), and the scripts' require passes it for a caller whose environment is a private one
/// ([`environment_with`])
static PRIVATE_REALM: u8 = 0;

/// [`PRIVATE_REALM`]'s address
pub(crate) fn private_marker() -> *mut std::ffi::c_void {
    std::ptr::addr_of!(PRIVATE_REALM).cast_mut().cast()
}

/// [`PRIVATE_REALM`] as the Luau value a require's `Vm` is
pub(crate) fn private_realm_value() -> LuaValue {
    LuaValue::LightUserData(mlua::LightUserData(private_marker()))
}

/// A require's `Vm` value as its VM and whether the requirer is the harness's own code
pub(crate) fn realm_of(value: &LuaValue) -> (Vm, bool) {
    match value {
        LuaValue::LightUserData(data) if data.0 == private_marker() => (Vm::Game, true),
        other => (super::vms::from_lua(other), false),
    }
}

/// Whether `module` is one of the harness's own: mounted as the harness or under it, or cloned from one of them ([`mark_harness_tree`],
/// dom.rs `Dom::harness_owned`, the DOM's own bit a slot, which Clone sets for its copies), wherever it has been moved since.
/// Provenance, not position: a module the harness mounted stays its own when moved out of its tree, and a module of the game's moved
/// under the harness stays the game's. The mark is the instance's, not its name's: another module put where it was is another's.
/// A word and a bit, no walk.
#[inline]
pub(crate) fn harness_owned(engine: &Engine, module: InstanceId) -> bool {
    engine.state.borrow().dom.harness_owned(module)
}

/// The harness module the run just mounted (record/run.rs) and the scripts mounted under it are the harness's own from now on
/// ([`harness_owned`])
pub(crate) fn mark_harness_tree(engine: &Engine, root: InstanceId) {
    let container = engine.reflection.class_id("LuaSourceContainer");
    let mut state = engine.state.borrow_mut();
    let mut scripts = state.dom.descendants(root);
    scripts.push(root);
    for id in scripts {
        if container.is_some_and(|container| engine.reflection.class(state.dom.at(id).class).is_a(container)) {
            state.dom.set_harness_owned(id);
        }
    }
    drop(state);
    engine.modules.borrow_mut().harness_mounted = true;
}

/// The record a require of `module` reads: the harness's own copy when the requirer is the harness's own code in the game's VM and
/// the module is of the harness's tree; else the VM's one copy. So at identity 2 the game's code never gets the harness's modules'
/// values (the harness's entry functions, a helper it set up with its Context): requiring one, it gets a copy of its own, loaded
/// as any module is; and the game's modules the harness requires are the game's, one copy for both. The Studio VM (identities 4 and
/// 5) and an Actor's are VMs of their own already.
fn private_realm(engine: &Engine, vm: Vm, private_requirer: bool, module: InstanceId) -> RecordKey {
    (vm, module, private_requirer && vm == Vm::Game && harness_owned(engine, module))
}

/// RequireBegin(Target, Caller): see prelude.luau Require.
pub fn require_begin(lua: &Lua, engine: &Rc<Engine>, (target, caller, vm): (LuaValue, LuaValue, Vm)) -> LuaResult<LuaMultiValue> {
    require_begin_in(lua, engine, target, caller, (vm, false))
}

/// [`require_begin`] in a realm ([`realm_of`]: the VM, and whether the requirer is the harness's own code), as the prelude's Require
/// and the scripts' require ask it (lua/globals.rs)
pub(crate) fn require_begin_in(lua: &Lua, engine: &Rc<Engine>, target: LuaValue, caller: LuaValue, (vm, private_requirer): (Vm, bool)) -> LuaResult<LuaMultiValue> {
    let caller_id = match &caller {
        LuaValue::UserData(ud) => instance_of_ud(ud),
        _ => None,
    };
    let module = match &target {
        LuaValue::String(path) => {
            // (the requiring script is the calling Luau function's environment's `script`: lua/builtins.rs require_function; none
            // when no Luau function called, false)
            if matches!(caller, LuaValue::Boolean(false)) {
                return error_result(lua, NO_LUAU_CALLER.into(), 0);
            }
            match resolve_path(engine, &path.as_bytes(), caller_id) {
                Ok(Some(module)) => module,
                Ok(None) => return error_result(lua, format!("Unable to require module from given path '{}'", path.to_string_lossy()), 0),
                Err(message) => return error_result(lua, message, 0),
            }
        }
        LuaValue::Number(_) | LuaValue::Integer(_) => {
            let text = lua.coerce_string(target.clone())?.map(|s| s.to_string_lossy()).unwrap_or_default();
            // (a playing client's text, measured, Studio 0.744: tools/parity/probes/errors.luau; a server downloads the asset,
            // which ree cannot offline)
            if !engine.options.server() {
                return error_result(lua, format!("require(assetId) cannot be called from a client.  assetId = {text}"), 0);
            }
            return error_result(lua, format!("require(assetId) is not supported offline (asset {text})"), 0);
        }
        LuaValue::UserData(ud) if instance_of_ud(ud).is_some() => instance_of_ud(ud).unwrap(),
        _ => return error_result(lua, "Attempted to call require with invalid argument(s).".into(), 0),
    };
    let module_script = engine.reflection.k(crate::reflection::KClass::ModuleScript);
    if Some(engine.state.borrow().dom.at(module).class) != module_script {
        if let LuaValue::String(path) = &target {
            return error_result(lua, format!("Unable to require module from given path '{}'", path.to_string_lossy()), 0);
        }
        return error_result(lua, "Attempted to call require with invalid argument(s).".into(), 0);
    }
    let key = private_realm(engine, vm, private_requirer, module);

    {
        let refs = engine.modules.borrow();
        if let Some(record) = refs.records.get(&key) {
            match record.status {
                Status::Done => {
                    crate::profiler::caches::hit(crate::profiler::caches::Cache::Requires);
                    // (a module required again: cost.rs REQUIRE_KEPT)
                    engine.state.borrow().sched.charge(crate::cost::REQUIRE_KEPT);
                    return Ok(LuaMultiValue::from_iter([LuaValue::Integer(0), record.result.clone().unwrap_or(LuaValue::Nil)]));
                }
                Status::Error => {
                    return error_result(lua, record.failure.into(), 0);
                }
                Status::Loading => {}
            }
        }
    }
    {
        let mut refs = engine.modules.borrow_mut();
        let loading_now = refs.loading_now.contains(&key);
        if let Some(record) = refs.records.get_mut(&key)
            && record.status == Status::Loading
        {
            let current = lua.current_thread();
            // (recursive: the module's chunk is running in the chain of loads this require is part of, the chunk itself or a
            // thread it runs without a yield between, however deep (a cycle of modules raises in its last module). A thread
            // the chunk's thread resumes after it yielded, or any other thread, waits; so a cycle with a yield in it waits
            // for ever, as on a client: measured, a 0.747 client and server, tools/parity/probes/engine_threads.luau)
            if loading_now || record.owner.as_ref().map(thread_key) == Some(thread_key(&current)) {
                return error_result(lua, RECURSIVE.into(), 0);
            }
            // (a thread that cannot yield does not wait for it: lua/mod.rs NOT_YIELDABLE; measured in a 0.747
            // playing client and server, tools/parity/probes/yield_refused_require.luau)
            if !super::yieldable(&current) {
                return error_result(lua, super::NOT_YIELDABLE.into(), 0);
            }
            record.waiting.push(current);
            return Ok(LuaMultiValue::from_iter([LuaValue::Integer(2)]));
        }
    }
    crate::profiler::caches::miss(crate::profiler::caches::Cache::Requires);
    // JSON modules (Rojo `.json`) evaluate to the decoded value
    let (json, path, studio_only) = {
        let state = engine.state.borrow();
        let instance = state.dom.at(module);
        (instance.has(flags::JSON_MODULE), instance.source_path().cloned(), instance.has(flags::STUDIO_ONLY))
    };
    if let Some(path) = &path {
        engine.modules.borrow_mut().files.insert(path.to_string());
    }
    // (a JSON module that runs the source Rojo writes for it takes that source here, and loads below as a script would)
    let runs_source = json && path.as_ref().is_some_and(|path| matches!(parse_bjson(engine, path), Err(message) if message == JSON_RUNS_SOURCE));
    if let (true, false, Some(path)) = (json, runs_source, &path) {
        let decoded = decode_json(lua, engine, path);
        let mut refs = engine.modules.borrow_mut();
        return match decoded {
            Ok(value) => {
                refs.records.insert(key, Record { status: Status::Done, result: Some(value.clone()), ..Record::loading() });
                Ok(LuaMultiValue::from_iter([LuaValue::Integer(0), value]))
            }
            Err(message) => {
                refs.records.insert(key, Record { status: Status::Error, ..Record::loading() });
                drop(refs);
                let name = engine.state.borrow().dom.full_name(&engine.reflection, module);
                error_result(lua, invalid_json_module(&name, &message), 0)
            }
        };
    }
    if let (true, Some(path)) = (runs_source, &path) {
        if let Err(message) = json_source_instead(engine, module, path) {
            let name = engine.state.borrow().dom.full_name(&engine.reflection, module);
            engine.modules.borrow_mut().records.insert(key, Record { status: Status::Error, ..Record::loading() });
            return error_result(lua, invalid_json_module(&name, &message), 0);
        }
    }

    // File-backed modules with no in-memory override borrow the shared `Arc<[u8]>` source and
    // precompiled bytecode directly without copying the source bytes into a per-instance `Rc<[u8]>`,
    // while storing the `Arc<[u8]>` on the instance so `.Source`, `Clone()`, and Actor VMs all keep
    // seeing the first-read text for the rest of the session.
    // (the text's hash, by which the VM matches it with the texts it compiled, comes with the file's read and stays with the
    // pinned text: an Actor's VM, requiring the module again, hashes nothing)
    // (a file whose bytecode the module store has is pinned by its name and digest, its text not read: `.Source` and the
    // like read it then, once, and a second VM loads the same bytecode by the digest)
    enum Source {
        Local(Rc<[u8]>),
        Shared(std::sync::Arc<[u8]>),
        File(std::sync::Arc<crate::files::FileText>),
    }
    let (in_memory_source, pinned, pinned_file, pinned_hash) = {
        let state = engine.state.borrow();
        let instance = state.dom.at(module);
        let script = instance.cold().script.as_deref();
        (instance.source().cloned(), script.and_then(|script| script.pinned_source.clone()), instance.pinned_file().cloned(), instance.pinned_hash())
    };
    let own_source = || match engine.state.borrow().dom.raw_get(module, K::Source as NameId) {
        Some(Value::String(source)) => Some((Source::Local(Rc::from(source.as_bytes())), None, None)),
        _ => None,
    };
    let loaded = match (&in_memory_source, &pinned, &pinned_file, &path) {
        (Some(source), ..) => Some((Source::Local(source.clone()), None, None)),
        (None, Some(pinned), ..) => Some((Source::Shared(pinned.clone()), None, pinned_hash)),
        (None, None, Some(file), _) => Some((Source::File(file.clone()), file_bytecode(engine, file), pinned_hash)),
        (None, None, None, Some(path)) => {
            note_read(engine, path);
            match crate::timing::time("modules: read sources", || read_file_hashed(engine, path, true, false)) {
                Ok(FileRead { text, bytecode, hash, .. }) => {
                    let mut state = engine.state.borrow_mut();
                    let instance = state.dom.at_mut(module);
                    let source = match text {
                        Text::Held(bytes) => {
                            instance.set_pinned_source(Some(bytes.clone()));
                            Source::Shared(bytes)
                        }
                        Text::File(file) => {
                            instance.set_pinned_file(Some(file.clone()));
                            Source::File(file)
                        }
                    };
                    instance.set_pinned_hash(hash);
                    drop(state);
                    if let (Source::File(file), Some(bytecode)) = (&source, &bytecode) {
                        engine.modules.borrow_mut().pinned_bytecode.insert(*file.digest(), bytecode.clone());
                    }
                    Some((source, bytecode, hash))
                }
                Err(_) => own_source(),
            }
        }
        (None, None, None, None) => own_source(),
    };
    let Some((source, precompiled, hash)) = loaded else {
        let name = engine.state.borrow().dom.full_name(&engine.reflection, module);
        let message = if studio_only {
            format!("Module {name} exists only in Studio (its source is not in the project)")
        } else {
            format!("Module {name} has no source")
        };
        return error_result(lua, message, 0);
    };
    let (source_len, chunk_text) = match &source {
        Source::Local(bytes) => (bytes.len(), ChunkText::Bytes(bytes)),
        Source::Shared(bytes) => (bytes.len(), ChunkText::Bytes(bytes)),
        Source::File(file) => (file.len(), ChunkText::File(file)),
    };

    engine.modules.borrow_mut().records.insert(key, Record::loading());
    // (a module's first require loads its chunk: cost.rs required, by its source's bytes)
    let loading = crate::cost::required(source_len, engine.options.server());
    match compile_in_with(lua, engine, module, chunk_text, precompiled, hash, vm, key.2, true) {
        Ok(chunk) => {
            engine.state.borrow().sched.charge(loading);
            Ok(LuaMultiValue::from_iter([LuaValue::Integer(3), LuaValue::Function(chunk), instance_value(lua, engine, module)?]))
        }
        Err(error) => {
            // A source that does not compile fails the module as an error in its chunk does: the compiler's message (named by the
            // module itself) is logged once as an error, with no stack and no ScriptContext.Error, and this require and every later
            // one raise LOAD_FAILED, a fixed Source too (measured, a 0.747 playing client: tools/parity/probes/script_env.luau)
            let message = super::super::scheduler::error_message(&error);
            engine.output_error_with_script(message, None, None, false);
            finish(lua, engine, key, Err(LOAD_FAILED));
            error_result(lua, LOAD_FAILED.into(), 0)
        }
    }
}

/// Records a module's outcome and wakes the threads waiting for it at once, in the order they began to wait (the first requirer
/// first), before deferred work its chunk queued (measured, a 0.747 client and server: tools/parity/probes/engine_threads.luau)
fn finish(lua: &Lua, engine: &Rc<Engine>, key: RecordKey, result: Result<LuaValue, &'static str>) {
    let waiting = {
        let mut refs = engine.modules.borrow_mut();
        let Some(record) = refs.records.get_mut(&key) else { return };
        match result {
            Ok(value) => {
                record.status = Status::Done;
                record.result = Some(value);
            }
            Err(failure) => {
                record.status = Status::Error;
                record.failure = failure;
            }
        }
        record.owner = None;
        std::mem::take(&mut record.waiting)
    };
    for thread in waiting {
        crate::scheduler::resume(lua, engine, &thread, LuaMultiValue::new());
    }
}

/// RequireRun(Chunk, Module): runs the module's chunk RequireBegin answered with (status 3) on a thread of its own, as a client
/// does (measured, a 0.747 client and server: tools/parity/probes/engine_threads.luau): the chunk is that thread's bottom, so
/// `debug.info(2)` in it is nil and a traceback in it lists the module alone; the requiring thread is "normal" while it runs; the
/// thread starts with the module's memory category (its script's Name), and an error it raises is logged as that thread's uncaught
/// error (its own stack, ScriptContext.Error naming the module), before or after a yield alike. Answers as RequireBegin does: 0 and
/// the module's value, 1 with the message every require of it raises (level 0), or 2 when the chunk yielded: the requiring thread
/// waits for it (resumed when it ends, then asks again), or raises `thread is not yieldable` where it cannot yield while the chunk
/// goes on (measured: tools/parity/probes/yield_refused_require.luau). The chunk's thread is the module's owner, and the module is
/// in the chain of loads running now ([`ModuleRecords::loading_now`]) until it returns or first yields.
pub fn require_run(lua: &Lua, engine: &Rc<Engine>, (chunk, module, vm): (LuaFunction, LuaValue, Vm)) -> LuaResult<LuaMultiValue> {
    require_run_in(lua, engine, chunk, module, (vm, false))
}

/// [`require_run`] in a realm ([`require_begin_in`])
pub(crate) fn require_run_in(lua: &Lua, engine: &Rc<Engine>, chunk: LuaFunction, module: LuaValue, (vm, private_requirer): (Vm, bool)) -> LuaResult<LuaMultiValue> {
    let LuaValue::UserData(ud) = module else { return Err(LuaError::runtime("RequireRun: module expected")) };
    let module = instance_of_ud(&ud).ok_or_else(|| LuaError::runtime("RequireRun: module expected"))?;
    // (the record RequireBegin made, a moment ago in the same require: nothing ran between)
    let key = private_realm(engine, vm, private_requirer, module);
    let globals = chunk.environment();
    let owner = super::vms::chunk_owner(super::vms::running_owner(lua));
    let thread = lua.create_thread(chunk)?;
    // (the chunk's thread reads the module's environment as its globals and belongs to no script's run: a 0.747 client's module
    // chunk reads getfenv(0) as its own, and what it starts goes on when the requiring script stops: scripts.rs; it runs at its
    // requirer's identity and in its VM: lua/vms.rs chunk_owner)
    crate::scripts::set_thread(lua, &thread, globals.as_ref(), owner);
    {
        let mut refs = engine.modules.borrow_mut();
        if let Some(record) = refs.records.get_mut(&key) {
            record.owner = Some(thread.clone());
        }
        refs.loading_now.push(key);
    }
    let ran = crate::scheduler::resume_own(lua, engine, &thread, LuaMultiValue::new(), crate::scheduler::Report::Uncaught);
    {
        let mut refs = engine.modules.borrow_mut();
        if let Some(index) = refs.loading_now.iter().rposition(|&entry| entry == key) {
            refs.loading_now.remove(index);
        }
    }
    if let crate::scheduler::Ran::Yielded = ran {
        engine.state.borrow_mut().sched.await_end(&thread, crate::scheduler::ThreadEnd::Module { key });
        let current = lua.current_thread();
        if !super::yieldable(&current) {
            return error_result(lua, super::NOT_YIELDABLE.into(), 0);
        }
        if let Some(record) = engine.modules.borrow_mut().records.get_mut(&key) {
            record.waiting.push(current);
        }
        return Ok(LuaMultiValue::from_iter([LuaValue::Integer(2)]));
    }
    match chunk_outcome(lua, engine, key, ran) {
        Ok(value) => Ok(LuaMultiValue::from_iter([LuaValue::Integer(0), value])),
        Err(failure) => error_result(lua, failure.into(), 0),
    }
}

/// A module's chunk ended after it yielded (scheduler.rs ThreadEnd::Module): its outcome finishes the module
pub(crate) fn chunk_ended(lua: &Lua, engine: &Rc<Engine>, key: RecordKey, ran: crate::scheduler::Ran) {
    let _ = chunk_outcome(lua, engine, key, ran);
}

/// What a module's chunk ended with makes the module's value, or its failure (one value returned, or [`NOT_ONE_VALUE`]; an error
/// it raised was logged as its thread's: [`LOAD_FAILED`]), and wakes the threads waiting for it
fn chunk_outcome(lua: &Lua, engine: &Rc<Engine>, key: RecordKey, ran: crate::scheduler::Ran) -> Result<LuaValue, &'static str> {
    let outcome = match ran {
        crate::scheduler::Ran::Returned(mut values) if values.len() == 1 => Ok(values.pop_front().unwrap_or(LuaValue::Nil)),
        crate::scheduler::Ran::Returned(_) | crate::scheduler::Ran::Yielded => Err(NOT_ONE_VALUE),
        crate::scheduler::Ran::Raised(_) => {
            // (the error a client reports for the module: cost.rs REQUIRE_FAILED)
            engine.state.borrow().sched.charge(crate::cost::REQUIRE_FAILED[usize::from(engine.options.server())]);
            Err(LOAD_FAILED)
        }
    };
    finish(lua, engine, key, outcome.clone());
    outcome
}

/// Modules.Require from the engine (no calling script): runs on the current thread.
pub fn require(lua: &Lua, engine: &Engine, module: InstanceId) -> LuaResult<LuaValue> {
    let prelude = engine.prelude();
    let require: LuaFunction = prelude.exports.get("Require")?;
    require.call((instance_value(lua, engine, module)?, LuaValue::Nil, LuaValue::Nil))
}

/// Each module's result, for the modules that returned (diagnostics: `lua::holders`).
impl ModuleRecords {
    pub fn results(&self) -> Vec<(InstanceId, LuaValue)> {
        self.records.iter().filter(|((vm, _, _), _)| *vm == Vm::Game).filter_map(|(&(_, module, _), record)| Some((module, record.result.clone()?))).collect()
    }

    /// Cached result for `(vm, module)` when it has already loaded (`Status::Done`), for the direct C-API require fast path
    /// (lua/builtins.rs), which takes no module of the harness's own tree ([`harness_owned`]): the shared record alone.
    #[inline]
    pub(crate) fn cached_result(&self, vm: Vm, module: InstanceId) -> Option<Option<&LuaValue>> {
        self.records.get(&(vm, module, false)).filter(|record| record.status == Status::Done).map(|record| record.result.as_ref())
    }
}

/// Modules.Reset
pub fn reset(engine: &Engine, module: InstanceId) {
    engine.modules.borrow_mut().records.retain(|&(_, required, _), _| required != module);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stamp the mount saved when it listed a module is not the file's: a module edited after the listing is read
    /// again (source and bytecode), and one deleted after it is not found.
    #[test]
    fn a_compiled_module_follows_the_file_not_its_listing() {
        reuse_compiled_modules();
        let directory = std::env::temp_dir().join(format!("ree-compiled-source-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("Module.luau");
        let path = file.to_string_lossy().into_owned();
        std::fs::write(&file, "return 'before 1'").unwrap();
        let listed_stamp = crate::files::stamp(&file).unwrap();
        let engine = Engine::new(crate::Options::default()).unwrap();
        engine.state.borrow_mut().project.stamps.insert(path.clone(), listed_stamp);
        let original = read_file(&engine, &path).unwrap();
        // (the new source is two bytes longer, so its stamp differs whatever the clock's resolution)
        std::fs::write(&file, "return 'before two'").unwrap();
        assert_ne!(crate::files::stamp(&file), Some(listed_stamp), "the edit changes the file's stamp");
        let edited = read_file(&engine, &path).unwrap();
        std::fs::remove_file(&file).unwrap();
        let deleted = read_file(&engine, &path);
        std::fs::remove_dir(&directory).unwrap();
        assert_eq!(&*original.0, b"return 'before 1'");
        assert_eq!(&*edited.0, b"return 'before two'");
        assert_eq!(Lua::new().load(&*edited.1.unwrap()).eval::<String>().unwrap(), "before two");
        assert_eq!(deleted.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }

    /// A file's text is hashed with its read, as the module store's key of its bytecode, and the hash stays with the text the
    /// process keeps: a later read gives it, and the chunk key of that text (the kept allocation or equal bytes of the same
    /// file, as an Actor's VM or a loopback run's other side compiles it) takes it. Only a text no read hashed is hashed for
    /// its key, and a kept text read without compiling once, at its first require.
    #[test]
    fn a_kept_sources_hash_is_taken_with_its_read_and_once() {
        reuse_compiled_modules();
        let directory = std::env::temp_dir().join(format!("ree-kept-hash-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&directory).unwrap();
        let path_of = |name: &str, text: &str| {
            let file = directory.join(name);
            std::fs::write(&file, text).unwrap();
            file.to_string_lossy().into_owned()
        };
        let (path, raw_path) = (path_of("Module.luau", "return 'kept hash'"), path_of("Raw.luau", "return 'read without compiling'"));
        settle();
        let engine = Engine::new(crate::Options::default()).unwrap();
        let script_at = |path: &str| {
            let mut state = engine.state.borrow_mut();
            let class = engine.reflection.class_id("ModuleScript").unwrap();
            let id = crate::instance::create_named(&mut state, &engine.reflection, class, "Kept");
            state.dom.at_mut(id).set_source_path(Some(Rc::from(path)));
            id
        };
        let (script, raw_script) = (script_at(&path), script_at(&raw_path));
        let hashes = || TEXT_HASHES.with(std::cell::Cell::get);
        let before = hashes();
        let read = read_file_hashed(&engine, &path, true, true).unwrap();
        let hash = read.hash.expect("a Luau file read to be compiled carries its text's hash");
        assert!(read.bytecode.is_some());
        let Text::File(file) = &read.text else { panic!("a Luau file with bytecode is kept as its file, not as a held text") };
        let source = read.text.bytes().expect("the text the file was read into");
        assert_eq!(hash, digest_hash(&store::sha256(&source)), "the hash is the first eight bytes of the text's SHA-256");
        assert_eq!(*file.digest(), store::sha256(&source));
        let again = read_file_hashed(&engine, &path, true, false).unwrap();
        assert!(matches!(&again.text, Text::File(kept) if kept.digest() == file.digest()) && again.hash == Some(hash), "the kept file and its hash");
        let wanted: ChunkKey = (Vm::Game, source.len(), hash);
        assert_eq!(chunk_key(&engine, script, Vm::Game, &source, Some(hash)), wanted, "with the read's hash");
        assert_eq!(chunk_key(&engine, script, Vm::Game, &source, None), wanted, "the kept text, without it");
        assert_eq!(chunk_key(&engine, script, Vm::Game, &source.to_vec(), None), wanted, "equal bytes of the same file");
        assert_eq!(hashes(), before, "the read's hash was the store key's, and nothing hashed the text again");
        // (a text that is not the file's: one byte changed, the same length)
        let mut other = source.to_vec();
        *other.last_mut().unwrap() ^= 1;
        let other_key = chunk_key(&engine, script, Vm::Game, &other, None);
        assert_eq!((other_key.1, other_key.2), (source.len(), digest_hash(&store::sha256(&other))));
        assert_ne!(other_key.2, hash);
        assert_eq!(hashes(), before + 1, "a text no read hashed is hashed for its key");
        // (a read that compiles nothing takes no hash: the first chunk key of the kept text does, once)
        let raw_read = read_file_hashed(&engine, &raw_path, false, true).unwrap();
        assert!(raw_read.bytecode.is_none() && raw_read.hash.is_none());
        let Text::Held(raw) = raw_read.text else { panic!("a text read without compiling is held") };
        let raw_key = chunk_key(&engine, raw_script, Vm::Game, &raw, None);
        assert_eq!(raw_key.2, digest_hash(&store::sha256(&raw)));
        assert_eq!(chunk_key(&engine, raw_script, Vm::Game, &raw, None), raw_key);
        assert_eq!(read_file_hashed(&engine, &raw_path, false, true).unwrap().hash, Some(raw_key.2), "kept with the text from then on");
        assert_eq!(hashes(), before + 2);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// Waits until a file written or changed just now is settled ([`crate::files::FileStamp::SETTLE`]), and a little more.
    fn settle() {
        #[cfg(windows)]
        let settle = std::time::Duration::from_nanos(crate::files::FileStamp::SETTLE * 100);
        #[cfg(not(windows))]
        let settle = std::time::Duration::from_nanos(crate::files::FileStamp::SETTLE);
        std::thread::sleep(settle + std::time::Duration::from_millis(15));
    }

    /// (a) A file the module store knows by its stamp, and whose content's bytecode it holds, is loaded without being
    /// opened: no source byte is read, in the process that stored it and in the next. (b) Any edit is read and compiled
    /// again, also one of the same length whose modification time is put back (the length and modification time a
    /// listing holds are then as before: the change time and the content tell). A file written a moment ago is not
    /// stored by its stamp, and a text that does not compile is held, not stored.
    #[test]
    fn a_file_the_store_knows_by_its_stamp_loads_without_being_read_and_any_edit_is_read_again() {
        let folder = store_folder("stat-index");
        let directory = std::env::temp_dir().join(format!("ree-stat-index-{}-{}", std::process::id(), crate::files::now_ticks()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("Module.luau");
        let path = file.to_string_lossy().into_owned();
        let abi = [11u8; 32];
        let store = store::Store::open_at(folder.clone(), abi);
        let load = |store: &store::Store| load_file(&path, true, true, true, false, Some(store)).unwrap();
        let value = |read: &FileRead| Lua::new().load(&**read.bytecode.as_ref().expect("bytecode")).eval::<String>().unwrap();
        let set_modified = |time: std::time::SystemTime| std::fs::File::options().write(true).open(&file).unwrap().set_modified(time).unwrap();
        let read_bytes = crate::files::source_bytes_read;
        let text_a = b"return 'stamp index a'";
        let len = text_a.len() as u64;
        std::fs::write(&file, text_a).unwrap();
        // a file whose times are not settled (here: a modification time an hour ahead, whatever the machine's pace) is
        // read each time: its stamp could stay the same through another write
        set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600));
        let (before, loads) = (read_bytes(), stamp_loads());
        let cold = load(&store);
        assert_eq!((read_bytes() - before, value(&cold).as_str()), (len, "stamp index a"));
        assert!(matches!(&cold.text, Text::File(file) if !file.is_read()), "a require keeps the file's name and digest, not its text");
        let unsettled = load(&store);
        assert_eq!((read_bytes() - before, stamp_loads() - loads), (2 * len, 0), "an unsettled file is read again");
        assert_eq!(unsettled.bytecode.as_deref(), cold.bytecode.as_deref());
        if !crate::files::file_stamp(&file).is_some_and(|stamp| stamp.strict()) {
            // (a file system without file ids or change times: nothing is ever loaded by a stamp there)
            let _ = std::fs::remove_dir_all(&directory);
            return;
        }
        // settled: read once more, and its stamp stored with its content's digest
        set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(10));
        settle();
        load(&store);
        assert_eq!((read_bytes() - before, stamp_loads() - loads), (3 * len, 0));
        // (a) from then on the file is not opened
        let before = read_bytes();
        let warm = load(&store);
        assert_eq!((read_bytes() - before, stamp_loads() - loads), (0, 1), "a file the store knows by its stamp was read");
        assert!(matches!(&warm.text, Text::File(file) if !file.is_read() && file.len() as u64 == len));
        assert_eq!(warm.hash, Some(digest_hash(&store::sha256(text_a))));
        assert_eq!(value(&warm), "stamp index a");
        // (the next process: only the store's files)
        store.flush();
        let second = store::Store::open_at(folder.clone(), abi);
        let other = load(&second);
        assert_eq!((read_bytes() - before, stamp_loads() - loads, value(&other).as_str()), (0, 2, "stamp index a"));
        #[cfg(windows)]
        assert!(other.bytecode.as_ref().unwrap().is_mapped(), "the bytecode is read in place from the store's file");
        // (a read that holds the text, a source read's or a require's outside a batch: the file is read under the stamp
        // the store knows, so its bytecode is the store's and the text is the one the bytecode was of)
        let wanted = load_file(&path, true, true, true, true, Some(&second)).unwrap();
        assert_eq!((read_bytes() - before, stamp_loads() - loads), (len, 2), "a read that holds the text reads the file");
        assert!(matches!(&wanted.text, Text::File(file) if file.is_read()), "the text is held with the file's name");
        assert_eq!(wanted.text.bytes().as_deref(), Some(&text_a[..]));
        assert_eq!((wanted.hash, wanted.bytecode.as_deref()), (other.hash, other.bytecode.as_deref()), "by the stamp's digest");
        assert_eq!(read_bytes() - before, len, "and once");

        // (b) an edit of the same length, its modification time put back
        let plain = crate::files::stamp(&file);
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::write(&file, b"return 'stamp index b'").unwrap();
        set_modified(modified);
        assert_eq!(crate::files::stamp(&file), plain, "the length and the modification time are as before the edit");
        let before = read_bytes();
        let edited = load(&second);
        assert_eq!((read_bytes() - before, value(&edited).as_str()), (len, "stamp index b"), "the edited file is read and compiled");
        assert_eq!(edited.hash, Some(digest_hash(&store::sha256(b"return 'stamp index b'"))));
        // (the text the first read deferred is not the file's any more)
        assert!(cold.text.bytes().is_none(), "a deferred text never reads another content as its own");
        assert!(matches!(&cold.text, Text::File(file) if file.is_lost()));
        // (and the text a read held stays that text)
        assert_eq!(wanted.text.bytes().as_deref(), Some(&text_a[..]));
        // once settled, the new content is loaded by its stamp
        settle();
        load(&second);
        let before = read_bytes();
        let warm = load(&second);
        assert_eq!((read_bytes() - before, value(&warm).as_str()), (0, "stamp index b"));
        // an edit that moves the modification time, as any editor's
        std::fs::write(&file, b"return 'stamp index c'").unwrap();
        let before = read_bytes();
        assert_eq!((value(&load(&second)).as_str(), read_bytes() - before), ("stamp index c", len));
        // a text that does not compile is held, for the error its compile from text reports
        std::fs::write(&file, b"return return").unwrap();
        let broken = load(&second);
        assert!(broken.bytecode.is_none() && matches!(&broken.text, Text::Held(text) if &**text == b"return return"));
        drop((store, second));
        let _ = std::fs::remove_dir_all(&directory);
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// A module required from a file the module store knows is loaded from the stored bytecode, nothing compiled: the
    /// instance pins the file with the text the bytecode was compiled from (a run that is not a batch on frozen files
    /// holds it: [`holds_text`]), and its source is that text without another read, whatever the file holds by then.
    #[test]
    fn a_required_module_the_store_knows_is_loaded_from_its_bytecode_and_pins_the_text_it_was_compiled_from() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("ree-unread-module-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("Unread.luau");
        let path = file.to_string_lossy().into_owned();
        let text = format!("return 'unread {nanos}'");
        std::fs::write(&file, &text).unwrap();
        settle();
        // an engine that requires the module: (engine, VM, module, the module's value, source bytes read by the require)
        let run = || {
            let engine = Engine::new(crate::Options::default()).unwrap();
            let lua = Lua::new();
            crate::lua::start(&lua, &engine).unwrap();
            let module = {
                let mut state = engine.state.borrow_mut();
                let class = engine.reflection.class_id("ModuleScript").unwrap();
                let id = crate::instance::create_named(&mut state, &engine.reflection, class, "Unread");
                state.dom.at_mut(id).set_source_path(Some(Rc::from(path.as_str())));
                id
            };
            let before = crate::files::source_bytes_read();
            let value = match require(&lua, &engine, module).unwrap() {
                LuaValue::String(value) => value.to_string_lossy(),
                other => panic!("the module's value: {other:?}"),
            };
            let read = crate::files::source_bytes_read() - before;
            (engine, lua, module, value, read)
        };
        let (first, _first_lua, _, value, read) = run();
        assert_eq!((value, read), (format!("unread {nanos}"), text.len() as u64), "the first require reads and compiles the file");
        let stored = store::for_engine(&first).is_some() && crate::files::file_stamp(&file).is_some_and(|stamp| stamp.strict());
        if stored {
            let (engine, _lua, module, value, read) = run();
            // (once another test of this process shares compiled modules, an engine's read goes through the process's
            // kept sources, which answer a one-shot process without looking at the file: nothing is read then)
            assert!(value == format!("unread {nanos}") && (read == 0 || read == text.len() as u64), "the next engine loads the stored bytecode: {value} {read}");
            assert_eq!(engine.modules.borrow().text_compiles, 0, "and compiles nothing");
            assert!(engine.state.borrow().dom.at(module).pinned_file().is_some_and(|file| file.is_read()), "the module pins its file with the text");
            // the file is written after the require: the module's source is the text it was loaded from, read no more
            std::fs::write(&file, "return 'another text'").unwrap();
            let before = crate::files::source_bytes_read();
            assert_eq!(source_of(&engine, module), Some(text.clone().into_bytes()));
            assert!(!source_lost(&engine, module));
            assert_eq!(crate::files::source_bytes_read() - before, 0, "its source was read with the require");
        }
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// A batch on frozen files pins a required module's file unread. When that file is written all the same before
    /// the text is first asked for, the text the module was loaded from is gone: the module's source is then lost, not
    /// what the file holds now, and a chunk is neither compiled nor listed from the other text. (The deferred read is
    /// asked for here by hand, as a batch's require leaves it: the process's frozen flag is not this test's to set.)
    #[test]
    fn a_pinned_file_written_before_its_text_is_read_gives_no_text_and_never_the_new_one() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("ree-lost-source-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("Pinned.luau");
        let path = file.to_string_lossy().into_owned();
        let text_a = b"return 'text a'";
        std::fs::write(&file, text_a).unwrap();
        let engine = Engine::new(crate::Options::default()).unwrap();
        let lua = Lua::new();
        crate::lua::start(&lua, &engine).unwrap();
        // (as a batch's require pins it: the file's name, length and digest, the text unread, with A's bytecode)
        let read = load_file(&path, true, true, true, false, None).unwrap();
        let Text::File(pinned) = read.text.clone() else { panic!("a file with bytecode is kept as its file") };
        assert!(!pinned.is_read());
        let module = {
            let mut state = engine.state.borrow_mut();
            let class = engine.reflection.class_id("ModuleScript").unwrap();
            let id = crate::instance::create_named(&mut state, &engine.reflection, class, "Pinned");
            let instance = state.dom.at_mut(id);
            instance.set_source_path(Some(Rc::from(path.as_str())));
            instance.set_pinned_file(Some(pinned.clone()));
            instance.set_pinned_hash(read.hash);
            id
        };
        engine.modules.borrow_mut().pinned_bytecode.insert(*pinned.digest(), read.bytecode.clone().unwrap());
        // B takes A's place, the same length
        std::fs::write(&file, b"return 'text b'").unwrap();
        assert_eq!(source_of(&engine, module), None, "the file's new text is not the module's source");
        assert!(source_lost(&engine, module));
        assert_eq!(read_source(&engine, module).err(), Some(format!("Pinned: {SOURCE_LOST}")), "a harness's read raises it too");
        let source: LuaResult<String> = lua.load("return (...).Source").call(instance_value(&lua, &engine, module).unwrap());
        let message = source.expect_err("a Source read raises").to_string();
        assert!(message.contains(SOURCE_LOST), "{message}");
        // the module still loads, from the bytecode of the text it was pinned with
        match require(&lua, &engine, module).unwrap() {
            LuaValue::String(value) => assert_eq!(value.to_string_lossy(), "text a"),
            other => panic!("the module's value: {other:?}"),
        }
        // and a compile that needs the text (its bytecode gone) fails instead of compiling the other text
        let compiled = compile_named(&lua, &engine, module, ChunkText::File(&pinned), None, Vm::Game, false, "Pinned", None, "=Pinned");
        assert!(compiled.is_err_and(|error| error.to_string().contains("was written after it was required")));
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// A service's kept source answers for its file only in the state it was read in, by the file's whole stamp: an
    /// edit of the same length whose modification time is put back, and another file of that length and time renamed
    /// into its place, are both read again. A file whose stamp was fresh when it was read is read each time.
    #[test]
    fn a_services_kept_source_is_checked_by_the_files_whole_stamp() {
        let folder = store_folder("live-stamp");
        let directory = std::env::temp_dir().join(format!("ree-live-stamp-{}-{}", std::process::id(), crate::files::now_ticks()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("Live.luau");
        let path = file.to_string_lossy().into_owned();
        let store = store::Store::open_at(folder.clone(), [12u8; 32]);
        let compiled = CompiledSources { entries: Default::default() };
        // (a service: sources kept between runs, each read checked against the file)
        let read = || compiled.read_as(&path, true, false, Some(&store), true, false).unwrap();
        let text = |read: &FileRead| read.text.bytes().expect("a held text").to_vec();
        let value = |read: &FileRead| Lua::new().load(&**read.bytecode.as_ref().expect("bytecode")).eval::<String>().unwrap();
        let set_modified = |file: &std::path::Path, time: std::time::SystemTime| std::fs::File::options().write(true).open(file).unwrap().set_modified(time).unwrap();
        let read_bytes = crate::files::source_bytes_read;
        let len = b"return 'live a'".len() as u64;
        std::fs::write(&file, b"return 'live a'").unwrap();
        // not settled (a modification time ahead of the clock, whatever the machine's pace): read each time
        set_modified(&file, std::time::SystemTime::now() + std::time::Duration::from_secs(3600));
        let before = read_bytes();
        assert_eq!((text(&read()), text(&read())), (b"return 'live a'".to_vec(), b"return 'live a'".to_vec()));
        assert_eq!(read_bytes() - before, 2 * len, "a file whose stamp was fresh when it was read is read again");
        // settled: read once more, then kept
        set_modified(&file, std::time::SystemTime::now() - std::time::Duration::from_secs(10));
        settle();
        read();
        let before = read_bytes();
        let kept = read();
        assert_eq!((read_bytes() - before, text(&kept), value(&kept).as_str()), (0, b"return 'live a'".to_vec(), "live a"), "a settled file in the state it was read in is not read again");
        if !crate::files::file_stamp(&file).is_some_and(|stamp| stamp.strict()) {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        }
        // an edit of the same length, its modification time put back: the length and modification time are as before
        let plain = crate::files::stamp(&file);
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::write(&file, b"return 'live b'").unwrap();
        set_modified(&file, modified);
        assert_eq!(crate::files::stamp(&file), plain, "the length and the modification time are as before the edit");
        let edited = read();
        assert_eq!((text(&edited), value(&edited).as_str()), (b"return 'live b'".to_vec(), "live b"), "the edited file is read and compiled again");
        settle();
        read();
        let before = read_bytes();
        assert_eq!((text(&read()), read_bytes() - before), (b"return 'live b'".to_vec(), 0));
        // another file of the same length and modification time, renamed into its place
        let other = directory.join("Other.luau");
        std::fs::write(&other, b"return 'live c'").unwrap();
        set_modified(&other, modified);
        std::fs::rename(&other, &file).unwrap();
        assert_eq!(crate::files::stamp(&file), plain, "the length and the modification time are as before the rename");
        let replaced = read();
        assert_eq!((text(&replaced), value(&replaced).as_str()), (b"return 'live c'".to_vec(), "live c"), "the file put in its place is read and compiled");
        drop(store);
        let _ = std::fs::remove_dir_all(&directory);
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// A read made ahead ([`Prefetch`]) is handed to a require only while its file is in the state it was read in: one
    /// written since, the same length and its modification time put back, is dropped and read as it is.
    #[test]
    fn a_read_made_ahead_is_handed_over_only_for_the_file_as_it_was_read() {
        let folder = store_folder("prefetch-stamp");
        let directory = std::env::temp_dir().join(format!("ree-prefetch-stamp-{}-{}", std::process::id(), crate::files::now_ticks()));
        std::fs::create_dir_all(&directory).unwrap();
        let set_modified = |file: &std::path::Path, time: std::time::SystemTime| std::fs::File::options().write(true).open(file).unwrap().set_modified(time).unwrap();
        let files: Vec<std::path::PathBuf> = ["Same.luau", "Edited.luau", "Fresh.luau"].iter().map(|name| directory.join(name)).collect();
        let paths: Vec<String> = files.iter().map(|file| file.to_string_lossy().into_owned()).collect();
        for file in &files {
            std::fs::write(file, b"return 'ahead a'").unwrap();
            set_modified(file, std::time::SystemTime::now() - std::time::Duration::from_secs(10));
        }
        settle();
        // (its stamp fresh when it is read ahead: a modification time ahead of the clock)
        set_modified(&files[2], std::time::SystemTime::now() + std::time::Duration::from_secs(3600));
        let prefetch = Prefetch::start_with(Some(store::Store::open_at(folder.clone(), [13u8; 32])), paths.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while prefetch.ready.lock().unwrap().len() < paths.len() {
            assert!(std::time::Instant::now() < deadline, "the reads ahead never finished");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let plain = crate::files::stamp(&files[1]);
        let modified = std::fs::metadata(&files[1]).unwrap().modified().unwrap();
        std::fs::write(&files[1], b"return 'ahead b'").unwrap();
        set_modified(&files[1], modified);
        assert_eq!(crate::files::stamp(&files[1]), plain, "the length and the modification time are as before the edit");
        let same = prefetch.take(&paths[0]).expect("an unchanged file's read is handed over");
        assert_eq!(same.text.bytes().as_deref(), Some(&b"return 'ahead a'"[..]));
        assert!(prefetch.take(&paths[0]).is_none(), "once");
        if crate::files::file_stamp(&files[1]).is_some_and(|stamp| stamp.strict()) {
            assert!(prefetch.take(&paths[1]).is_none(), "a file written since its read ahead is read again");
        }
        assert!(prefetch.take(&paths[2]).is_none(), "a read under a fresh stamp answers for nothing later");
        let _ = std::fs::remove_dir_all(&directory);
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// A file's stamp is stored with its content's digest only when it was settled as the read began. A stamp that
    /// was fresh then is not stored however long the hashing and the compile took afterwards: counted from the end of
    /// the compile, a fresh stamp passed for settled, and a write within the same tick of the file system's clock
    /// after the read would have been answered with the old content's bytecode from then on.
    #[cfg(windows)]
    #[test]
    fn a_stamp_that_was_fresh_when_its_file_was_read_is_not_stored_however_long_the_compile_takes() {
        let folder = store_folder("settle-start");
        let directory = std::env::temp_dir().join(format!("ree-settle-start-{}-{}", std::process::id(), crate::files::now_ticks()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("Slow.luau");
        let path = file.to_string_lossy().into_owned();
        let store = store::Store::open_at(folder.clone(), [14u8; 32]);
        let settle_time = std::time::Duration::from_nanos(crate::files::FileStamp::SETTLE * 100);
        // (a text whose compile outlasts the settle time several times over)
        let mut proven = false;
        for attempt in 0..6u32 {
            let mut text = format!("local x = {attempt}\n");
            for _ in 0..200_000 {
                text.push_str("x = (x or 0) + 1\n");
            }
            text.push_str("return 'slow'");
            std::fs::write(&file, &text).unwrap();
            let began = std::time::Instant::now();
            let read = load_file(&path, true, true, true, false, Some(&store)).unwrap();
            let took = began.elapsed();
            assert!(read.bytecode.is_some());
            let Some(stamp) = crate::files::file_stamp(&file).filter(crate::files::FileStamp::strict) else { break };
            assert_eq!(store.source_digest(&path, &stamp).is_some(), read.settled, "a stamp is stored exactly when it was settled as the read began");
            // (a machine that paused between the write and the read: the stamp was settled by then, try again)
            if read.settled || took < settle_time * 3 {
                continue;
            }
            assert!(stamp.settled_at(crate::files::now_ticks()), "(by the end of the compile the stamp is older than the settle time)");
            proven = true;
            // a read that begins after the settle time stores it
            let again = load_file(&path, true, true, true, false, Some(&store)).unwrap();
            assert!(again.settled && store.source_digest(&path, &stamp) == Some(store::sha256(text.as_bytes())));
            break;
        }
        let strict = crate::files::file_stamp(&file).is_some_and(|stamp| stamp.strict());
        assert!(proven || !strict, "no attempt read the file under a fresh stamp and compiled for longer than the settle time");
        drop(store);
        let _ = std::fs::remove_dir_all(&directory);
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// A chunk whose functions tell everything a script can see of them    /// A chunk whose functions tell everything a script can see of them: values, upvalues, varargs, nested closures,
    /// environments, errors with their lines, tracebacks and `debug.info`.
    const LAZY_PROBE: &str = r##"
local calls = 0
local function counter()
    local count = 0
    return function(step)
        count += step or 1
        calls += 1
        return count
    end
end
local function sum(...)
    local total = 0
    for _, value in { ... } do
        total += value
    end
    return total
end
local function fails(message)
    error(message)
end
local function deep(depth)
    if depth == 0 then
        return debug.traceback("deep")
    end
    return (deep(depth - 1))
end
local function reads()
    return marker
end
local module = {}
function module.describe(out)
    local next = counter()
    table.insert(out, `count {next()} {next(4)} {next()} calls {calls}`)
    table.insert(out, `sum {sum(1, 2, 3, 4)} {sum()}`)
    local ok, message = pcall(fails, "boom")
    table.insert(out, `error {ok} {message}`)
    local ok2, message2 = pcall(fails, { code = 7 })
    table.insert(out, `error value {ok2} {type(message2)} {message2.code}`)
    table.insert(out, deep(3))
    for _, f in { counter, sum, fails, deep, reads, module.describe } do
        local source, line, name, arity, variadic = debug.info(f, "slna")
        table.insert(out, `info {source} {line} {name} {arity} {variadic}`)
    end
    table.insert(out, `env {getfenv(reads) == getfenv(module.describe)} {reads()}`)
    setfenv(reads, { marker = "replaced" })
    table.insert(out, `setfenv {reads()} {getfenv(reads).marker} {getfenv(module.describe).marker}`)
    local thread = coroutine.wrap(function(a)
        local b = coroutine.yield(sum(a, 1))
        return (deep(1)), b
    end)
    table.insert(out, `thread {thread(1)}`)
    table.insert(out, `thread {select("#", thread(5))}`)
    return #out
end
function module.never()
    return "never called", counter, sum
end
return module
"##;

    /// What `LAZY_PROBE`'s `describe` writes when its chunk is loaded by `load`, in an environment whose `marker` is
    /// "global" (and what the VM held for lazily loaded chunks before and after the calls)
    fn probe_lines(lua: &Lua, load: impl FnOnce(&LuaTable) -> LuaResult<LuaFunction>) -> Vec<String> {
        let env = lua.create_table().unwrap();
        env.raw_set("marker", "global").unwrap();
        let meta = lua.create_table().unwrap();
        meta.raw_set("__index", lua.globals()).unwrap();
        env.set_metatable(Some(meta)).unwrap();
        let chunk = load(&env).unwrap();
        let module: LuaTable = chunk.call(()).unwrap();
        let out = lua.create_table().unwrap();
        let count: usize = module.get::<LuaFunction>("describe").unwrap().call(&out).unwrap();
        let lines: Vec<String> = out.sequence_values::<String>().map(Result::unwrap).collect();
        assert_eq!(lines.len(), count);
        lines
    }

    /// A lazily loaded chunk behaves, to a script, as the same bytecode loaded whole: values, upvalues, varargs,
    /// environments (`getfenv`, `setfenv`), errors and their lines, tracebacks, `debug.info`, coroutines. Its functions
    /// are built when they are first called: the VM holds the bytecode while one is unbuilt and no longer.
    #[test]
    fn a_lazily_loaded_chunk_behaves_as_one_loaded_whole_and_builds_its_functions_when_called() {
        let bytecode = StoredBytes::from_vec(compiler().compile(LAZY_PROBE).unwrap());
        let whole = {
            let lua = Lua::new();
            probe_lines(&lua, |env| lua.load(&*bytecode).set_mode(mlua::chunk::ChunkMode::Binary).set_name("=Workspace.Probe").set_environment(env.clone()).into_function())
        };
        assert!(whole.iter().any(|line| line == "error false Workspace.Probe:19: boom"), "{whole:#?}");
        assert!(whole.iter().any(|line| line.starts_with("deep\nWorkspace.Probe:23 function deep\nWorkspace.Probe:25 function deep\n")), "{whole:#?}");
        assert!(whole.iter().any(|line| line == "info Workspace.Probe 3 counter 0 false"), "{whole:#?}");
        assert!(whole.iter().any(|line| line == "setfenv replaced replaced global"), "{whole:#?}");

        let lua = Lua::new();
        let held = lazy_backings_here();
        let lazy = probe_lines(&lua, |env| load_lazy(&lua, &bytecode, "=Workspace.Probe", env));
        assert_eq!(lazy, whole);
        // (`never` was not called: its stub, and so the VM's handle of the bytecode, is still there. This thread's
        // count: the process's moves with the VMs of the tests that run beside this one.)
        assert_eq!(lazy_backings_here() - held, 1, "this test's VM holds one buffer more than before");
        drop(lua);
        assert_eq!(lazy_backings_here() - held, 0);
    }

    /// The VM holds a lazily loaded chunk's bytecode itself, from the load until the chunk's last unbuilt function is
    /// built or collected, and a VM that closes lets go of every buffer it held: no handle of the caller's is needed
    /// (the bytes are read again, long after the caller dropped its own, when a function is first called), and none
    /// stays behind.
    #[test]
    fn the_vm_holds_a_lazy_chunks_bytecode_until_no_unbuilt_function_is_left() {
        // (this thread's count, which only this test's VMs move. The process's count moves with every VM that loads
        // lazily on another thread, a `--native` engine of any test among them: read as a difference, it failed this
        // test whenever one loaded or closed between two of its lines, and a lock on this test alone kept none out.)
        const SOURCE: &str = "local function a() return 'a' end\nlocal function b() return 'b' .. a() end\nreturn { a = a, b = b, c = function() return 'c' end }";
        let held = |before: isize| lazy_backings_here() - before;
        let compiled = compiler().compile(SOURCE).unwrap();

        // every function built: the VM lets go of the bytecode with the last
        let before = lazy_backings_here();
        let lua = Lua::new();
        let module: LuaTable = {
            let bytecode = StoredBytes::from_vec(compiled.clone());
            let chunk = load_lazy(&lua, &bytecode, "=Lazy", &lua.globals()).unwrap();
            // (the caller's own handle goes here: the VM's keeps the bytes)
            drop(bytecode);
            chunk.call(()).unwrap()
        };
        assert_eq!(held(before), 1, "three unbuilt functions hold the bytecode");
        lua.gc_collect().unwrap();
        // (the compiler inlined `a` into `b`: calling `b` builds `b` alone)
        assert_eq!(module.get::<LuaFunction>("b").unwrap().call::<String>(()).unwrap(), "ba");
        assert_eq!(module.get::<LuaFunction>("c").unwrap().call::<String>(()).unwrap(), "c");
        assert_eq!(held(before), 1, "a is not built yet");
        assert_eq!(module.get::<LuaFunction>("a").unwrap().call::<String>(()).unwrap(), "a");
        assert_eq!(held(before), 0, "the last function was built: the bytecode is released");
        assert_eq!(module.get::<LuaFunction>("b").unwrap().call::<String>(()).unwrap(), "ba");

        // unbuilt functions that are collected release it too
        let chunk = load_lazy(&lua, &StoredBytes::from_vec(compiled.clone()), "=Lazy", &lua.globals()).unwrap();
        let unused: LuaTable = chunk.call(()).unwrap();
        assert_eq!(held(before), 1);
        drop((chunk, unused));
        lua.gc_collect().unwrap();
        lua.gc_collect().unwrap();
        assert_eq!(held(before), 0, "the chunk's functions were collected unbuilt");

        // a chunk of one function needs its bytecode no more once it is loaded
        let single = load_lazy(&lua, &StoredBytes::from_vec(compiler().compile("return 41 + 1").unwrap()), "=Single", &lua.globals()).unwrap();
        assert_eq!((held(before), single.call::<i64>(()).unwrap()), (0, 42));

        // bytes that are no bytecode: an error, as from a whole load, and nothing held
        let broken = load_lazy(&lua, &StoredBytes::from_vec(b"\0=Broken:1: not bytecode".to_vec()), "=Broken", &lua.globals());
        assert!(broken.is_err());
        assert_eq!(held(before), 0);

        // a VM that closes with unbuilt functions lets go of all of it
        {
            let closing = Lua::new();
            let kept: Vec<LuaTable> = (0..3)
                .map(|_| load_lazy(&closing, &StoredBytes::from_vec(compiled.clone()), "=Lazy", &closing.globals()).unwrap().call(()).unwrap())
                .collect();
            assert_eq!(held(before), 3);
            assert_eq!(kept[1].get::<LuaFunction>("a").unwrap().call::<String>(()).unwrap(), "a");
            drop(kept);
        }
        assert_eq!(held(before), 0, "a closed VM holds no bytecode");
        drop((module, single));
        drop(lua);
        assert_eq!(held(before), 0);
    }

    /// An engine whose modules load lazily requires a file-backed module to the same value, the same errors and the
    /// same tracebacks as one that loads it whole; by default only a `--native` engine loads lazily, whose scripts'
    /// Luau the work clock does not count.
    #[test]
    fn an_engine_that_loads_lazily_requires_a_module_as_one_that_loads_whole() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("ree-lazy-module-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("Lazy.luau");
        let path = file.to_string_lossy().into_owned();
        std::fs::write(&file, format!("-- {nanos}\n{LAZY_PROBE}")).unwrap();
        let run = |lazy: Option<bool>, native: bool| {
            let engine = Engine::new(crate::Options { native, ..Default::default() }).unwrap();
            let lua = Lua::new();
            crate::lua::start(&lua, &engine).unwrap();
            if !native {
                interpret_modules(&engine);
            }
            if let Some(lazy) = lazy {
                set_lazy_chunks(&engine, lazy);
            }
            let module = {
                let mut state = engine.state.borrow_mut();
                let class = engine.reflection.class_id("ModuleScript").unwrap();
                let id = crate::instance::create_named(&mut state, &engine.reflection, class, "Lazy");
                state.dom.at_mut(id).set_source_path(Some(Rc::from(path.as_str())));
                id
            };
            let on = lazy_chunks(&engine);
            let value = match require(&lua, &engine, module).unwrap() {
                LuaValue::Table(value) => value,
                other => panic!("the module's value: {other:?}"),
            };
            let out = lua.create_table().unwrap();
            let count: usize = value.get::<LuaFunction>("describe").unwrap().call(&out).unwrap();
            let lines: Vec<String> = out.sequence_values::<String>().map(Result::unwrap).collect();
            assert_eq!(lines.len(), count);
            (on, lines)
        };
        // (twice whole: the second engine loads the bytecode the first stored)
        let (_, first) = run(Some(false), false);
        let (whole_on, whole) = run(Some(false), false);
        assert!(!whole_on);
        assert_eq!(whole, first);
        assert!(whole.iter().any(|line| line == "error false Lazy:20: boom"), "{whole:#?}");
        let (lazy_on, lazy) = run(Some(true), false);
        assert!(lazy_on, "an interpreting engine loads lazily when asked to");
        assert_eq!(lazy, whole);
        // (the default: an engine that counts its scripts' Luau loads whole, a `--native` one lazily)
        if lazy_override().is_none() {
            assert!(!run(None, false).0, "the default mode's work clock counts a script's instructions: whole loads");
            #[cfg(feature = "jit")]
            if unsafe { mlua::ffi::luau_codegen_supported() } != 0 {
                let (native_on, native) = run(None, true);
                assert!(native_on, "a --native engine loads lazily");
                assert_eq!(native, whole);
            }
        }
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// No engine loads lazily while a profile samples its thread: the profiling suite's, and as well the time and the
    /// allocation profile of the older kind, which the rule left out (their listings then missed every function built
    /// after its chunk was loaded).
    #[test]
    fn no_engine_loads_lazily_under_a_time_or_an_allocation_profile() {
        let engine = Engine::new(crate::Options::default()).unwrap();
        let lua = Lua::new();
        crate::lua::start(&lua, &engine).unwrap();
        interpret_modules(&engine);
        set_lazy_chunks(&engine, true);
        if crate::profiler::active() || crate::boundary::active() {
            return;
        }
        assert!(lazy_chunks(&engine), "asked for, and no profile on this thread");
        for (time, allocations) in [(true, false), (false, true), (true, true)] {
            let before = crate::luau_profile::set_active_here(time, allocations);
            let lazy = lazy_chunks(&engine);
            crate::luau_profile::set_active_here(before.0, before.1);
            assert!(!lazy, "a profile of the older kind (time {time}, allocations {allocations}) keeps loads whole");
        }
        assert!(lazy_chunks(&engine));
    }

    /// If a background worker panics while owning an in-flight engine Luau slot, waiting callers
    /// wake up, the dead slot is removed, and the waiter compiles the chunk itself.
    /// A single flight's owner that panics in its work answers its waiters with an error and frees the key: the waiter
    /// returns (it waited for ever before), and the key's next run does its own work.
    #[test]
    fn a_single_flights_owner_that_panics_wakes_its_waiters_and_frees_the_key() {
        let flight = std::sync::Arc::new(SingleFlight::<u32>::new());
        let entered = std::sync::Arc::new(std::sync::Barrier::new(2));
        let release = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let owner = {
            let (flight, entered, release) = (flight.clone(), entered.clone(), release.clone());
            std::thread::spawn(move || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    flight.run("key", || {
                        entered.wait();
                        let (lock, cvar) = &*release;
                        let mut go = lock.lock().unwrap();
                        while !*go {
                            go = cvar.wait(go).unwrap();
                        }
                        drop(go);
                        panic!("the owner's work panics");
                    })
                }))
                .is_err()
            })
        };
        entered.wait();
        let waiter = {
            let flight = flight.clone();
            std::thread::spawn(move || flight.run("key", || Ok(7)))
        };
        // (the waiter is on the owner's flight before the owner panics: it finds the key in flight, since only the owner's
        // end frees it; a waiter that came after the end would run its own work and answer 7, which the assertion refuses)
        while std::sync::Arc::strong_count(flight.inflight.lock().unwrap().get("key").expect("the key is in flight")) < 3 {
            std::thread::yield_now();
        }
        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        assert!(owner.join().expect("the owner's thread"), "the owner's work panicked");
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(waiter.join()).ok());
        let waited = receiver.recv_timeout(std::time::Duration::from_secs(20)).expect("the waiter returned").expect("the waiter's thread");
        assert_eq!(waited, Err(FLIGHT_OWNER_UNWOUND.to_string()));
        assert!(flight.inflight.lock().unwrap().is_empty(), "the key is free");
        assert_eq!(flight.run("key", || Ok(9)), Ok(9), "the key's next run does its own work");
    }

    #[test]
    fn a_panicking_engine_compile_wakes_waiters_and_falls_back() {
        static TEST_SOURCE: &str = "return 42";
        let key = engine_key(TEST_SOURCE);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let owner = std::thread::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = ensure_engine_bytecode_with(TEST_SOURCE, false, None, |_| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    panic!("simulated compiler panic");
                });
            }));
        });
        entered_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("owner entered compile");
        let (waiter_tx, waiter_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let res = ensure_engine_bytecode_with(TEST_SOURCE, true, None, |src| {
                engine_compiler().compile(src).map_err(|e| e.to_string())
            });
            let _ = waiter_tx.send(res);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let waiters_joined = ENGINE_INFLIGHT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|(at, _)| *at == key)
                .is_some_and(|(_, slot)| std::sync::Arc::strong_count(slot) >= 3);
            if waiters_joined || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::yield_now();
        }
        release_tx.send(()).unwrap();
        let (bytecode, _) = waiter_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("waiter hung after owner panicked")
            .expect("foreground fallback compile");
        owner.join().unwrap();
        waiter.join().unwrap();
        assert_eq!(Lua::new().load(&*bytecode).eval::<i64>().unwrap(), 42);
        let still_inflight = ENGINE_INFLIGHT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(at, _)| *at == key);
        assert!(!still_inflight, "inflight entry leaked after panic");
        forget_engine_bytecode(TEST_SOURCE);
    }

    /// Two compiled-in texts that start at one address are two chunks, each loaded as itself: one is the start of the
    /// other. Kept by the address alone, the second to be made ready was answered with the first one's bytecode.
    #[test]
    fn engine_chunks_that_start_at_one_address_are_told_apart_by_their_length() {
        static WHOLE: &str = "return 1 + 41";
        let start: &'static str = &WHOLE[..8];
        assert_eq!((start, start.as_ptr()), ("return 1", WHOLE.as_ptr()));
        assert_ne!(engine_key(start), engine_key(WHOLE));
        let binary = |bytecode: &StoredBytes| Lua::new().load(&**bytecode).set_mode(mlua::chunk::ChunkMode::Binary).eval::<i64>().unwrap();
        for order in [[WHOLE, start], [start, WHOLE]] {
            forget_engine_bytecode(WHOLE);
            forget_engine_bytecode(start);
            for source in order {
                let (bytecode, _) = ensure_engine_bytecode(source, false, || None).unwrap();
                assert_eq!(binary(&bytecode), if source.len() == WHOLE.len() { 42 } else { 1 }, "{source:?}");
            }
        }
        forget_engine_bytecode(WHOLE);
        forget_engine_bytecode(start);
    }

    /// Drops what the process keeps of the chunk `source`, as a new process starts with none
    fn forget_engine_bytecode(source: &'static str) {
        let key = engine_key(source);
        if let Ok(mut kept) = ENGINE_BYTECODE.lock() {
            kept.retain(|(at, ..)| *at != key);
        }
    }

    /// A module store of its own in a new temporary folder, as a process opens the one of its state folder
    fn store_folder(name: &str) -> std::path::PathBuf {
        let folder = std::env::temp_dir().join(format!("ree-engine-chunks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        folder
    }

    /// A chunk of the engine's own Luau that one process compiled is in the module store for the next, which compiles none
    /// of it: its bytes are the ones the first compiled. A build with another engine compiler finds none of them, and nor
    /// does a script with the chunk's text.
    #[test]
    fn an_engine_chunk_one_process_compiled_is_the_next_ones_from_the_module_store() {
        static SOURCE: &str = "local stored = 40\nreturn stored + 2";
        let folder = store_folder("kept");
        let abi = [7u8; 32];
        let compiles = std::cell::Cell::new(0);
        let compile = |source: &'static str| {
            compiles.set(compiles.get() + 1);
            engine_compiler().compile(source).map_err(|error| error.to_string())
        };
        // the first process: its store holds nothing, so it compiles the chunk and puts it there
        let first_store = store::Store::open_at(folder.clone(), abi);
        let (first, first_stored) = ensure_engine_bytecode_with(SOURCE, false, Some(&first_store), &compile).unwrap();
        assert_eq!(compiles.get(), 1);
        assert!(!first_stored);
        // (asked for again there: the copy the process keeps, no compile)
        let (again, again_stored) = ensure_engine_bytecode_with(SOURCE, false, Some(&first_store), &compile).unwrap();
        assert_eq!((compiles.get(), again.ptr_id(), again_stored), (1, first.ptr_id(), false));
        first_store.flush();
        // the next process (it keeps nothing yet, and opens the folder itself): the chunk is read, not compiled
        forget_engine_bytecode(SOURCE);
        let reads = engine_store_reads();
        let second_store = store::Store::open_at(folder.clone(), abi);
        let (second, second_stored) = ensure_engine_bytecode_with(SOURCE, false, Some(&second_store), &compile).unwrap();
        assert_eq!(compiles.get(), 1, "a chunk the module store held was compiled again");
        assert_eq!(&*second, &*first);
        assert!(second_stored);
        assert!(engine_store_reads() > reads);
        assert_eq!(Lua::new().load(&*second).eval::<i64>().unwrap(), 42);
        // its key is the engine compiler's: another compiler's digest names another entry, and so does a script's text
        let key = engine_store_key(SOURCE, engine_compiler_digest());
        assert_eq!(key.kind, store::KIND_ENGINE_BYTECODE);
        assert!(second_store.get(&key).is_some());
        assert!(second_store.get(&engine_store_key(SOURCE, &[0u8; 32])).is_none());
        assert!(second_store.get(&store::key_for(store::KIND_STD_BYTECODE, SOURCE.as_bytes())).is_none());
        assert!(second_store.get(&store::EntryKey { kind: store::KIND_STD_BYTECODE, ..key }).is_none());
        // (with no store, a process compiles: REE_MODULE_CACHE=0)
        forget_engine_bytecode(SOURCE);
        let (unstored, unstored_flag) = ensure_engine_bytecode_with(SOURCE, false, None, &compile).unwrap();
        assert_eq!(compiles.get(), 2);
        assert!(!unstored_flag);
        assert_eq!(&*unstored, &*first);
        forget_engine_bytecode(SOURCE);
        // (the packs are mapped while anything reads them)
        drop((first, again, second, unstored, first_store, second_store));
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// Stored bytes that do not load are not the engine's failure: the chunk is compiled from its text and loaded, and the
    /// process keeps what it compiled from then on.
    #[test]
    fn an_engine_chunk_whose_stored_bytes_do_not_load_is_compiled_again() {
        static SOURCE: &str = "local broken = 20\nreturn broken + 22";
        let folder = store_folder("unloadable");
        let abi = [9u8; 32];
        // (bytecode whose version byte is 0 is a compile error's text, which no VM loads)
        let unloadable: std::sync::Arc<[u8]> = std::sync::Arc::from(&b"\0not the engine's chunk"[..]);
        let written = store::Store::open_at(folder.clone(), abi);
        written.put(engine_store_key(SOURCE, engine_compiler_digest()), unloadable.clone());
        written.flush();
        drop(written);
        forget_engine_bytecode(SOURCE);
        let disk = store::Store::open_at(folder.clone(), abi);
        let lua = Lua::new();
        let compiles = engine_compiles();
        let function = load_engine_luau_from(&lua, || Some(disk.clone()), SOURCE, "=rur.test", None).unwrap();
        assert_eq!(function.call::<i64>(()).unwrap(), 42);
        assert!(engine_compiles() > compiles);
        let (kept, stored) = kept_engine_bytecode(engine_key(SOURCE)).unwrap();
        assert!(!stored, "the process kept the stored bytes that did not load");
        assert_ne!(&*kept, &*unloadable);
        // (a second VM loads what the process compiled: no more compiles)
        let compiles = engine_compiles_here();
        let second = Lua::new();
        let function = load_engine_luau_from(&second, || Some(disk.clone()), SOURCE, "=rur.test", None).unwrap();
        assert_eq!(function.call::<i64>(()).unwrap(), 42);
        assert_eq!(engine_compiles_here(), compiles);
        forget_engine_bytecode(SOURCE);
        drop((kept, disk));
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// Two concurrent loaders that both receive corrupt stored bytes must BOTH recover cleanly: when loader A
    /// recompiles and flips the cached entry to `stored = false` before loader B handles its load failure,
    /// loader B must still recognize that its own buffer came from the store and reuse the freshly compiled chunk.
    #[test]
    fn two_concurrent_loaders_both_recover_from_corrupt_stored_engine_bytecode() {
        static SOURCE: &str = "local race = 19\nreturn race + 23";
        let folder = store_folder("concurrent-corrupt");
        let abi = [11u8; 32];
        let unloadable: std::sync::Arc<[u8]> = std::sync::Arc::from(&b"\0corrupt stored engine bytecode"[..]);
        let written = store::Store::open_at(folder.clone(), abi);
        written.put(engine_store_key(SOURCE, engine_compiler_digest()), unloadable);
        written.flush();
        drop(written);
        forget_engine_bytecode(SOURCE);
        let disk = store::Store::open_at(folder.clone(), abi);

        // Both loaders fetch the corrupt stored bytes before either recovers.
        let (bc_a, from_store_a) = ensure_engine_bytecode(SOURCE, false, || Some(disk.clone())).unwrap();
        let (bc_b, from_store_b) = ensure_engine_bytecode(SOURCE, false, || Some(disk.clone())).unwrap();
        assert!(from_store_a && from_store_b);

        // Loader A fails to load and recovers first, replacing ENGINE_BYTECODE with `stored = false`.
        let lua_a = Lua::new();
        assert!(lua_a.load(&*bc_a).set_mode(mlua::chunk::ChunkMode::Binary).into_function().is_err());
        let recovered_a = recompile_engine_bytecode(SOURCE).unwrap();
        assert_eq!(lua_a.load(&*recovered_a).set_mode(mlua::chunk::ChunkMode::Binary).eval::<i64>().unwrap(), 42);
        assert_eq!(kept_engine_bytecode(engine_key(SOURCE)).map(|(_, s)| s), Some(false));

        // Loader B now fails to load its stale `bc_b` and uses its own `from_store_b == true` flag to recover.
        let lua_b = Lua::new();
        assert!(lua_b.load(&*bc_b).set_mode(mlua::chunk::ChunkMode::Binary).into_function().is_err());
        assert!(from_store_b, "loader B must know its own buffer came from the store");
        let recovered_b = recompile_engine_bytecode(SOURCE).unwrap();
        assert_eq!(recovered_a.ptr_id(), recovered_b.ptr_id(), "loader B reuses loader A's fresh compile");
        assert_eq!(lua_b.load(&*recovered_b).set_mode(mlua::chunk::ChunkMode::Binary).eval::<i64>().unwrap(), 42);

        forget_engine_bytecode(SOURCE);
        drop((bc_a, bc_b, recovered_a, recovered_b, disk));
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn cached_require_normalizes_invalid_utf8_like_a_cold_require() {
        let engine = Rc::new(crate::Engine::new(crate::Options::default()).unwrap());
        let lua = Lua::new();
        super::super::start(&lua, &engine).unwrap();
        super::super::instance::install_test_source_access(&lua, &engine);
        let driver = {
            let mut state = engine.state.borrow_mut();
            let class = engine.reflection.class_id("ModuleScript").unwrap();
            crate::instance::create_named(&mut state, &engine.reflection, class, "Driver")
        };
        let env = environment(&lua, &engine, driver).unwrap();
        let chunk = lua.load(r#"
            local function make(name, source)
                local m = Instance.new("ModuleScript")
                m.Name = name
                __setSource(m, source)
                m.Parent = script
                return m
            end
            local raw = make(string.char(255), "return 1")
            make(utf8.char(0xfffd), "return 2")
            local path = "@self/" .. string.char(255)
            assert(require(path) == 2)
            assert(require(raw) == 1)
            assert(require(path) == 2)
        "#).set_environment(env).into_function().unwrap();
        super::super::globals::call(&lua, &engine, chunk, LuaMultiValue::new()).unwrap().finish(&lua, &engine).unwrap();
    }

    /// Cached `require(string)` C fast path: resolves `./`, `../`, `@self`, `@game`, case-insensitive aliases,
    /// backslashes, redundant slashes/dots, live DOM renames, non-ModuleScript errors, and no-Luau-caller errors.
    #[test]
    fn cached_require_by_string_c_fast_path_and_edges() {
        let engine = Rc::new(crate::Engine::new(crate::Options::default()).unwrap());
        let lua = Lua::new();
        super::super::start(&lua, &engine).unwrap();
        let rs = crate::services::get_service(&engine, engine.world().game, "ReplicatedStorage").unwrap();
        let folder_cls = engine.reflection.class_id("Folder").unwrap();
        let mod_cls = engine.reflection.class_id("ModuleScript").unwrap();
        let (root, sub, mod_a, mod_b, driver) = {
            let mut state = engine.state.borrow_mut();
            let root = crate::instance::create_named(&mut state, &engine.reflection, folder_cls, "ReqFast");
            let sub = crate::instance::create_named(&mut state, &engine.reflection, folder_cls, "Sub");
            let mod_a = crate::instance::create_named(&mut state, &engine.reflection, mod_cls, "ModA");
            let mod_b = crate::instance::create_named(&mut state, &engine.reflection, mod_cls, "ModB");
            let driver = crate::instance::create_named(&mut state, &engine.reflection, mod_cls, "Driver");
            state.dom.at_mut(mod_a).set_source(Some(Rc::from(&b"return { id = 10 }"[..])));
            state.dom.at_mut(mod_b).set_source(Some(Rc::from(&b"return { id = 20 }"[..])));
            (root, sub, mod_a, mod_b, driver)
        };
        super::super::instance::set_parent(&engine, root, Some(rs)).unwrap();
        super::super::instance::set_parent(&engine, sub, Some(root)).unwrap();
        super::super::instance::set_parent(&engine, mod_a, Some(sub)).unwrap();
        super::super::instance::set_parent(&engine, mod_b, Some(sub)).unwrap();
        super::super::instance::set_parent(&engine, driver, Some(root)).unwrap();

        let env = environment(&lua, &engine, driver).unwrap();
        let chunk = lua
            .load(
                r#"
                -- First require populates cache, subsequent requires hit the C string fast path
                local a1 = require("./Sub/ModA")
                local a2 = require("./Sub/ModA")
                local a3 = require(".\\Sub\\ModA")
                local a4 = require("././Sub//ModA")
                local a5 = require("@GAME/ReplicatedStorage/ReqFast/Sub/ModA")
                local a6 = require("@self/../Sub/ModA")
                assert(a1 == a2 and a2 == a3 and a3 == a4 and a4 == a5 and a5 == a6 and a1.id == 10)
                local b1 = require("./Sub/ModB")
                assert(b1.id == 20 and b1 == require("@game/ReplicatedStorage/ReqFast/Sub/ModB"))

                -- Live DOM rename is immediately visible (no stale path-to-result cache)
                local subFolder = script.Parent.Sub
                subFolder.ModA.Name = "ModARenamed"
                assert(not pcall(require, "./Sub/ModA"))
                assert(require("./Sub/ModARenamed") == a1)

                -- Non-ModuleScript, invalid alias, bad prefix, and no-Luau-caller error paths
                assert(not pcall(require, "./Sub"))
                assert(not pcall(require, "@bogus/ModB"))
                assert(not pcall(require, "Sub/ModB"))
                local co = coroutine.create(require)
                local ok = coroutine.resume(co, "./Sub/ModB")
                assert(not ok)
                "#,
            )
            .set_name("=Driver")
            .set_environment(env)
            .into_function()
            .unwrap();
        super::super::globals::call(&lua, &engine, chunk, LuaMultiValue::new()).unwrap().finish(&lua, &engine).unwrap();
    }
}

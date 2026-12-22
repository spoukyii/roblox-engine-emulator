//! A file's size and modification time without opening it, for caches that check a file is
//! unchanged (compiled module sources, converted bundles). `std::fs::metadata` opens a handle on
//! Windows, which with a virus scanner watching costs a hundred times a plain attribute query
//! (a recording's 1146 module checks took ~100 ms); `GetFileAttributesExW` reads the same
//! attributes from the path.

use std::path::Path;

/// What a cache compares: size, modification time (100 ns ticks on Windows, nanoseconds since
/// the Unix epoch elsewhere) and whether the path is a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Stamp {
    pub len: u64,
    pub modified: u64,
    pub directory: bool,
}

#[cfg(windows)]
pub fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::windows::ffi::OsStrExt;
    #[repr(C)]
    struct Data {
        attributes: u32,
        created: [u32; 2],
        accessed: [u32; 2],
        written: [u32; 2],
        size_high: u32,
        size_low: u32,
    }
    unsafe extern "system" {
        fn GetFileAttributesExW(name: *const u16, level: i32, data: *mut Data) -> i32;
    }
    const DIRECTORY: u32 = 0x10;
    let mut wide = [0u16; 241];
    let mut len = 0usize;
    for unit in path.as_os_str().encode_wide() {
        if len >= 240 {
            len = 241;
            break;
        }
        wide[len] = unit;
        len += 1;
    }
    if len > 240 {
        // (past MAX_PATH the plain call fails; std adds the \\?\ prefix)
        let metadata = std::fs::metadata(path).ok()?;
        let since_1601 = metadata.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |time| (time.as_nanos() / 100) as u64 + 116_444_736_000_000_000);
        return Some(Stamp { len: metadata.len(), modified: since_1601, directory: metadata.is_dir() });
    }
    wide[len] = 0;
    let mut data = Data { attributes: 0, created: [0; 2], accessed: [0; 2], written: [0; 2], size_high: 0, size_low: 0 };
    // GetFileExInfoStandard
    if unsafe { GetFileAttributesExW(wide.as_ptr(), 0, &mut data) } == 0 {
        return None;
    }
    Some(Stamp {
        len: (u64::from(data.size_high) << 32) | u64::from(data.size_low),
        modified: (u64::from(data.written[1]) << 32) | u64::from(data.written[0]),
        directory: data.attributes & DIRECTORY != 0,
    })
}

#[cfg(not(windows))]
pub fn stamp(path: &Path) -> Option<Stamp> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |time| time.as_nanos() as u64);
    Some(Stamp { len: metadata.len(), modified, directory: metadata.is_dir() })
}

/// The stamp of a directory listing's entry (no query of its own on Windows: the listing holds
/// it), as [`stamp`] gives it; None for a link, whose own stamp is not its target's.
pub fn entry_stamp(entry: &std::fs::DirEntry) -> Option<Stamp> {
    let kind = entry.file_type().ok()?;
    if kind.is_symlink() {
        return None;
    }
    let metadata = entry.metadata().ok()?;
    let since_epoch = metadata.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    #[cfg(windows)]
    let modified = (since_epoch.as_nanos() / 100) as u64 + 116_444_736_000_000_000;
    #[cfg(not(windows))]
    let modified = since_epoch.as_nanos() as u64;
    Some(Stamp { len: metadata.len(), modified, directory: metadata.is_dir() })
}

/// What tells one state of one file from every other: where it is (its volume and its id there), its length, and when its data
/// and the file itself last changed. A [`Stamp`] is the two a path query gives; this is what a cache compares that answers
/// for a file's content without reading it (the module store's index from a file to its compiled bytecode,
/// lua/module_store.rs). A same-length edit that keeps the modification time moves the change time, and another file put in
/// its place has another id.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FileStamp {
    /// The volume's serial number (Unix: the device)
    pub volume: u64,
    /// The file's id on its volume (Windows' 128-bit file id; Unix: the inode, then 0)
    pub file: [u64; 2],
    pub len: u64,
    /// When its data was last written, in [`Stamp::modified`]'s units
    pub modified: u64,
    /// When the file last changed in any way, its data, its attributes, its name or its links (Windows' change time, Unix's
    /// ctime), in the same units
    pub changed: u64,
}

impl FileStamp {
    /// How long before now a file's times must lie for its stamp to answer for its content: a write within one tick of the
    /// file system's clock after a read leaves the times as they were (NTFS and ReFS keep 100 ns and their clock ticks in
    /// milliseconds; other systems' file systems keep as little as two seconds)
    #[cfg(windows)]
    pub const SETTLE: u64 = 20_000_000 / 100;
    #[cfg(not(windows))]
    pub const SETTLE: u64 = 2_000_000_000;

    /// Whether the stamp names the file and its state as strictly as a system can: with a file id and a change time (a
    /// file system that keeps neither gives zeros, and nothing is trusted by such a stamp)
    pub fn strict(&self) -> bool {
        self.file != [0, 0] && self.changed != 0 && self.modified != 0
    }

    /// Whether both of its times lie more than [`Self::SETTLE`] before `now` ([`now_ticks`]): a file written or changed
    /// later than that may be written again within the same tick, with the same stamp
    pub fn settled_at(&self, now: u64) -> bool {
        self.modified.saturating_add(Self::SETTLE) < now && self.changed.saturating_add(Self::SETTLE) < now
    }

    /// Its fields as bytes, little-endian (a cache's key)
    pub fn bytes(&self) -> [u8; 48] {
        let mut bytes = [0u8; 48];
        for (index, field) in [self.volume, self.file[0], self.file[1], self.len, self.modified, self.changed].into_iter().enumerate() {
            bytes[index * 8..index * 8 + 8].copy_from_slice(&field.to_le_bytes());
        }
        bytes
    }
}

/// The time now in the units of a stamp's times (100 ns ticks since 1601 on Windows, nanoseconds since the Unix epoch
/// elsewhere); 0 when the clock reads before the epoch
pub fn now_ticks() -> u64 {
    let Ok(since_epoch) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else { return 0 };
    #[cfg(windows)]
    return (since_epoch.as_nanos() / 100) as u64 + 116_444_736_000_000_000;
    #[cfg(not(windows))]
    return since_epoch.as_nanos() as u64;
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;

    pub type Handle = *mut c_void;

    unsafe extern "system" {
        pub fn GetFileInformationByHandleEx(file: Handle, class: i32, information: *mut c_void, size: u32) -> i32;
        pub fn GetLastError() -> u32;
        pub fn FindFirstFileExW(name: *const u16, level: i32, data: *mut FindData, search: i32, filter: *const c_void, flags: u32) -> Handle;
        pub fn FindNextFileW(find: Handle, data: *mut FindData) -> i32;
        pub fn FindClose(find: Handle) -> i32;
    }

    pub const FILE_BASIC_INFO: i32 = 0;
    pub const FILE_STANDARD_INFO: i32 = 1;
    pub const FILE_ID_INFO: i32 = 18;
    pub const FILE_ID_EXTD_DIRECTORY_INFO: i32 = 19;
    pub const ERROR_NO_MORE_FILES: u32 = 18;
    pub const DIRECTORY: u32 = 0x10;
    pub const REPARSE_POINT: u32 = 0x400;
    /// A reparse tag's bit for a name that stands for another (a symbolic link, a junction): what std calls a symlink
    pub const NAME_SURROGATE: u32 = 0x2000_0000;
    pub const FIND_EX_INFO_BASIC: i32 = 1;
    pub const FIND_EX_SEARCH_NAME_MATCH: i32 = 0;
    pub const FIND_FIRST_EX_LARGE_FETCH: u32 = 2;

    #[repr(C)]
    #[derive(Default)]
    pub struct BasicInfo {
        pub created: i64,
        pub accessed: i64,
        pub written: i64,
        pub changed: i64,
        pub attributes: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct StandardInfo {
        pub allocated: i64,
        pub end: i64,
        pub links: u32,
        pub delete_pending: u8,
        pub directory: u8,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct IdInfo {
        pub volume: u64,
        pub file: [u8; 16],
    }

    /// WIN32_FIND_DATAW
    #[repr(C)]
    pub struct FindData {
        pub attributes: u32,
        pub created: [u32; 2],
        pub accessed: [u32; 2],
        pub written: [u32; 2],
        pub size_high: u32,
        pub size_low: u32,
        pub reparse_tag: u32,
        pub reserved: u32,
        pub name: [u16; 260],
        pub short_name: [u16; 14],
    }

    pub fn query<T: Default>(file: Handle, class: i32) -> Option<T> {
        let mut information = T::default();
        let done = unsafe { GetFileInformationByHandleEx(file, class, (&mut information as *mut T).cast(), std::mem::size_of::<T>() as u32) };
        (done != 0).then_some(information)
    }

    pub fn id(file: &[u8; 16]) -> [u64; 2] {
        [u64::from_le_bytes(file[..8].try_into().unwrap()), u64::from_le_bytes(file[8..].try_into().unwrap())]
    }
}

/// The stamp of an open file ([`FileStamp`]); None for a directory, and where the system gives no times.
#[cfg(windows)]
pub fn stamp_of(file: &std::fs::File) -> Option<FileStamp> {
    use std::os::windows::io::AsRawHandle;
    let handle = file.as_raw_handle() as windows::Handle;
    let basic: windows::BasicInfo = windows::query(handle, windows::FILE_BASIC_INFO)?;
    let standard: windows::StandardInfo = windows::query(handle, windows::FILE_STANDARD_INFO)?;
    if standard.directory != 0 {
        return None;
    }
    // (a file system without 128-bit ids, such as FAT, gives none: the stamp is not strict then)
    let id: windows::IdInfo = windows::query(handle, windows::FILE_ID_INFO).unwrap_or_default();
    Some(FileStamp { volume: id.volume, file: windows::id(&id.file), len: standard.end as u64, modified: basic.written as u64, changed: basic.changed as u64 })
}

#[cfg(unix)]
pub fn stamp_of(file: &std::fs::File) -> Option<FileStamp> {
    metadata_stamp(&file.metadata().ok()?)
}

#[cfg(unix)]
fn metadata_stamp(metadata: &std::fs::Metadata) -> Option<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    if metadata.is_dir() {
        return None;
    }
    let ticks = |seconds: i64, nanoseconds: i64| u64::try_from(seconds).unwrap_or(0).saturating_mul(1_000_000_000).saturating_add(u64::try_from(nanoseconds).unwrap_or(0));
    Some(FileStamp {
        volume: metadata.dev(),
        file: [metadata.ino(), 0],
        len: metadata.len(),
        modified: ticks(metadata.mtime(), metadata.mtime_nsec()),
        changed: ticks(metadata.ctime(), metadata.ctime_nsec()),
    })
}

#[cfg(not(any(unix, windows)))]
pub fn stamp_of(_file: &std::fs::File) -> Option<FileStamp> {
    None
}

/// The stamp of the file `path` ends at ([`FileStamp`], links followed), without reading it: one open that asks for no
/// access to its data on Windows, one `stat` on Unix.
#[cfg(windows)]
pub fn file_stamp(path: &Path) -> Option<FileStamp> {
    use std::os::windows::fs::OpenOptionsExt;
    const NO_ACCESS: u32 = 0;
    const SHARE_READ_WRITE_DELETE: u32 = 0b111;
    let file = std::fs::OpenOptions::new().access_mode(NO_ACCESS).share_mode(SHARE_READ_WRITE_DELETE).open(path).ok()?;
    stamp_of(&file)
}

#[cfg(unix)]
pub fn file_stamp(path: &Path) -> Option<FileStamp> {
    metadata_stamp(&std::fs::metadata(path).ok()?)
}

#[cfg(not(any(unix, windows)))]
pub fn file_stamp(_path: &Path) -> Option<FileStamp> {
    None
}

/// A file's read between two takes of its stamp ([`read_stamped`])
pub struct StampedRead {
    pub bytes: Vec<u8>,
    /// The stamp the bytes were read under: taken before the read and again after it, and given only when both are the
    /// same and the length is the bytes'
    pub stamp: Option<FileStamp>,
    /// The clock ([`now_ticks`]) when the read began, before the first take of the stamp
    pub started: u64,
}

impl StampedRead {
    /// Whether the stamp answers for the bytes from now on: it was taken twice the same and both of its times lay more
    /// than [`FileStamp::SETTLE`] before the read began. The age is measured from the read's start and never from a
    /// later moment (after a compile, or after the thread waited for a processor): a write that follows the read within
    /// the same tick of the file system's clock leaves the stamp as it is, and a clock read later would count the time
    /// the reader itself spent as the stamp's age and take such a stamp for settled.
    pub fn settled(&self) -> bool {
        self.stamp.is_some_and(|stamp| stamp.settled_at(self.started))
    }
}

/// A file's bytes and the stamp they were read under ([`FileStamp`]): taken from the open file before the read and again
/// after it, and given only when both are the same, so the bytes are the content of that state of the file (a writer
/// that changed the file meanwhile moved its times or its length). The clock is read first ([`StampedRead::started`]).
pub fn read_stamped(path: &Path) -> std::io::Result<StampedRead> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let started = now_ticks();
    let before = stamp_of(&file);
    let mut bytes = Vec::with_capacity(before.map_or(0, |stamp| stamp.len as usize).saturating_add(1));
    file.read_to_end(&mut bytes)?;
    count_source_read(bytes.len());
    let stamp = before.filter(|before| before.len == bytes.len() as u64 && stamp_of(&file) == Some(*before));
    Ok(StampedRead { bytes, stamp, started })
}

thread_local! {
    /// The bytes of module source files this thread read so far ([`source_bytes_read`])
    static SOURCE_BYTES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Counts a module source file's read of `bytes` bytes on this thread.
pub fn count_source_read(bytes: usize) {
    SOURCE_BYTES_READ.with(|count| count.set(count.get() + bytes as u64));
}

/// The bytes of module source files this thread read so far: [`read_stamped`]'s, a [`FileText`]'s, and the module
/// loader's other reads (lua/modules.rs). A module whose stamp and bytecode the module store holds adds nothing.
pub fn source_bytes_read() -> u64 {
    SOURCE_BYTES_READ.with(std::cell::Cell::get)
}

/// What a directory's listing says of an entry
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntryKind {
    File,
    Directory,
    /// A symbolic link or a junction: what it leads to is asked of the path
    Link,
}

impl EntryKind {
    /// What std's listing says of an entry, as this kind
    pub fn of(kind: std::fs::FileType) -> EntryKind {
        if kind.is_symlink() {
            EntryKind::Link
        } else if kind.is_dir() {
            EntryKind::Directory
        } else {
            EntryKind::File
        }
    }

    pub fn is_symlink(self) -> bool {
        self == EntryKind::Link
    }

    pub fn is_dir(self) -> bool {
        self == EntryKind::Directory
    }
}

/// An entry of a directory's listing ([`list_directory`])
#[derive(Clone, Debug)]
pub struct Listed {
    pub name: String,
    pub kind: EntryKind,
    /// A file's stamp as the listing holds it, when it holds all of one ([`FileStamp::strict`]); never a link's
    pub stamp: Option<FileStamp>,
    /// Its length and modification time ([`Stamp`]), as [`entry_stamp`] gives them; never a link's
    pub plain: Option<Stamp>,
}

/// A directory's entries with what its listing holds of each, read in large blocks without a query per entry: every
/// name, kind, length and time, and on a file system with file ids (NTFS, ReFS) each file's whole [`FileStamp`]. The
/// handle's own listing gives the ids and the change times (`FileIdExtdDirectoryInfo`); where a file system has none of
/// that, `FindFirstFileExW` lists with `FindExInfoBasic` (no 8.3 names looked up) and `FIND_FIRST_EX_LARGE_FETCH`, and the
/// entries carry no strict stamp. None when the directory cannot be listed this way or a name is not Unicode (the caller
/// lists as before, or takes the listing for invalid).
#[cfg(windows)]
pub fn list_directory(path: &Path) -> Option<Vec<Listed>> {
    list_by_handle(path).or_else(|| list_by_find(path))
}

#[cfg(not(windows))]
pub fn list_directory(_path: &Path) -> Option<Vec<Listed>> {
    None
}

#[cfg(windows)]
fn listed_kind(attributes: u32, reparse_tag: u32) -> EntryKind {
    // (as std's FileType: a reparse point whose tag is a name surrogate is a link, whatever it leads to)
    if attributes & windows::REPARSE_POINT != 0 && reparse_tag & windows::NAME_SURROGATE != 0 {
        EntryKind::Link
    } else if attributes & windows::DIRECTORY != 0 {
        EntryKind::Directory
    } else {
        EntryKind::File
    }
}

#[cfg(windows)]
fn decode_utf16le_name(raw: &[u8]) -> Option<String> {
    if raw.len() % 2 != 0 {
        return None;
    }
    let len = raw.len() / 2;
    let mut ascii = true;
    for chunk in raw.chunks_exact(2) {
        if chunk[1] != 0 || chunk[0] >= 0x80 {
            ascii = false;
            break;
        }
    }
    if ascii {
        let mut bytes = Vec::with_capacity(len);
        for chunk in raw.chunks_exact(2) {
            bytes.push(chunk[0]);
        }
        return String::from_utf8(bytes).ok();
    }
    if len <= 260 {
        let mut stack = [0u16; 260];
        for (dst, chunk) in stack.iter_mut().zip(raw.chunks_exact(2)) {
            *dst = u16::from_le_bytes([chunk[0], chunk[1]]);
        }
        return String::from_utf16(&stack[..len]).ok();
    }
    let units: Vec<u16> = raw.chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]])).collect();
    String::from_utf16(&units).ok()
}

#[cfg(windows)]
fn list_by_handle(path: &Path) -> Option<Vec<Listed>> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    const FILE_LIST_DIRECTORY: u32 = 0x1;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    thread_local! {
        // Reused per-thread 64 KiB 8-byte-aligned buffer so directory scans avoid per-directory 64 KiB alloc+zeroing
        static DIR_BLOCK: std::cell::RefCell<Vec<u64>> = std::cell::RefCell::new(Vec::new());
    }
    let directory = std::fs::OpenOptions::new().access_mode(FILE_LIST_DIRECTORY | SYNCHRONIZE).share_mode(0b111).custom_flags(BACKUP_SEMANTICS).open(path).ok()?;
    let handle = directory.as_raw_handle() as windows::Handle;
    let volume = windows::query::<windows::IdInfo>(handle, windows::FILE_ID_INFO)?.volume;
    DIR_BLOCK.with(|cell| {
        let mut block = cell.borrow_mut();
        if block.is_empty() {
            // (u64s: the entries hold 64-bit fields at multiples of 8 bytes)
            block.resize(64 * 1024 / 8, 0);
        }
        let mut entries = Vec::new();
        loop {
            let done = unsafe { windows::GetFileInformationByHandleEx(handle, windows::FILE_ID_EXTD_DIRECTORY_INFO, block.as_mut_ptr().cast(), (block.len() * 8) as u32) };
            if done == 0 {
                // (a file system that does not list this way fails the first call with another error)
                return (unsafe { windows::GetLastError() } == windows::ERROR_NO_MORE_FILES).then_some(entries);
            }
            let bytes: &[u8] = unsafe { std::slice::from_raw_parts(block.as_ptr().cast(), block.len() * 8) };
            let mut at = 0usize;
            loop {
                let field32 = |offset: usize| u32::from_le_bytes(bytes[at + offset..at + offset + 4].try_into().unwrap());
                let field64 = |offset: usize| u64::from_le_bytes(bytes[at + offset..at + offset + 8].try_into().unwrap());
                let (next, attributes, name_bytes, reparse_tag) = (field32(0) as usize, field32(56), field32(60) as usize, field32(68));
                let name_at = at + 88;
                if name_at + name_bytes > bytes.len() {
                    return None;
                }
                let raw_name = &bytes[name_at..name_at + name_bytes];
                if raw_name != [b'.', 0] && raw_name != [b'.', 0, b'.', 0] {
                    let name = decode_utf16le_name(raw_name)?;
                    let kind = listed_kind(attributes, reparse_tag);
                    let (len, modified, changed) = (field64(40), field64(24), field64(32));
                    let file = [field64(72), field64(80)];
                    let (stamp, plain) = match kind {
                        EntryKind::Link => (None, None),
                        EntryKind::Directory => (None, Some(Stamp { len, modified, directory: true })),
                        EntryKind::File => (Some(FileStamp { volume, file, len, modified, changed }).filter(FileStamp::strict), Some(Stamp { len, modified, directory: false })),
                    };
                    entries.push(Listed { name, kind, stamp, plain });
                }
                if next == 0 {
                    break;
                }
                at += next;
                if at + 88 > bytes.len() {
                    return None;
                }
            }
        }
    })
}

#[cfg(windows)]
fn list_by_find(path: &Path) -> Option<Vec<Listed>> {
    use std::os::windows::ffi::OsStrExt;
    // (past MAX_PATH the plain call fails: the caller lists through std, which adds the \\?\ prefix)
    let mut pattern: Vec<u16> = path.as_os_str().encode_wide().collect();
    if pattern.len() > 240 || pattern.contains(&0) {
        return None;
    }
    if !matches!(pattern.last(), Some(&unit) if unit == u16::from(b'\\') || unit == u16::from(b'/')) {
        pattern.push(u16::from(b'\\'));
    }
    pattern.extend([u16::from(b'*'), 0]);
    let mut data: windows::FindData = unsafe { std::mem::zeroed() };
    let find = unsafe { windows::FindFirstFileExW(pattern.as_ptr(), windows::FIND_EX_INFO_BASIC, &mut data, windows::FIND_EX_SEARCH_NAME_MATCH, std::ptr::null(), windows::FIND_FIRST_EX_LARGE_FETCH) };
    if find.is_null() || find as isize == -1 {
        return None;
    }
    let mut entries = Some(Vec::new());
    loop {
        let units = &data.name[..data.name.iter().position(|&unit| unit == 0).unwrap_or(data.name.len())];
        if units != [u16::from(b'.')] && units != [u16::from(b'.'); 2] {
            match (String::from_utf16(units), entries.as_mut()) {
                (Ok(name), Some(entries)) => {
                    let kind = listed_kind(data.attributes, data.reparse_tag);
                    let len = (u64::from(data.size_high) << 32) | u64::from(data.size_low);
                    let modified = (u64::from(data.written[1]) << 32) | u64::from(data.written[0]);
                    let plain = (kind != EntryKind::Link).then_some(Stamp { len, modified, directory: kind == EntryKind::Directory });
                    entries.push(Listed { name, kind, stamp: None, plain });
                }
                _ => entries = None,
            }
        }
        if unsafe { windows::FindNextFileW(find, &mut data) } == 0 {
            if unsafe { windows::GetLastError() } != windows::ERROR_NO_MORE_FILES {
                entries = None;
            }
            break;
        }
    }
    unsafe { windows::FindClose(find) };
    entries
}

/// A file's text that is read when something first asks for it: the file's path, its length and its content's SHA-256
/// as the cache that answered for it knows them. A module whose bytecode the module store had is loaded without its
/// source being read (lua/modules.rs); its `Source`, a profile's listing or a second compile read the text here, once.
/// The text is only ever the text of that digest: a file that holds anything else by then gives none, so a text is
/// never paired with bytecode compiled from another.
pub struct FileText {
    path: Box<str>,
    len: u64,
    digest: [u8; 32],
    /// The text, once the file was read for it: None when the file could not be read then or held another content
    text: std::sync::OnceLock<Option<std::sync::Arc<[u8]>>>,
}

/// How many [`FileText`]s read their file so far (tests: a module loaded from stored bytecode reads none)
static TEXT_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The files [`FileText`]s read so far, in this process.
pub fn text_reads() -> u64 {
    TEXT_READS.load(std::sync::atomic::Ordering::Relaxed)
}

impl FileText {
    /// The text of `path`, `len` bytes whose SHA-256 is `digest`, not read yet
    pub fn deferred(path: &str, len: u64, digest: [u8; 32]) -> std::sync::Arc<FileText> {
        std::sync::Arc::new(FileText { path: path.into(), len, digest, text: std::sync::OnceLock::new() })
    }

    /// The text of `path` as it was just read: `text`, whose SHA-256 is `digest`
    pub fn held(path: &str, digest: [u8; 32], text: std::sync::Arc<[u8]>) -> std::sync::Arc<FileText> {
        std::sync::Arc::new(FileText { path: path.into(), len: text.len() as u64, digest, text: std::sync::OnceLock::from(Some(text)) })
    }

    /// A copy of its own (in the heap allocations go to now: crate::alloc), with a copy of the text when it was read
    pub fn copied(&self) -> std::sync::Arc<FileText> {
        let text = match self.text.get() {
            Some(text) => std::sync::OnceLock::from(text.as_ref().map(|text| std::sync::Arc::from(&**text))),
            None => std::sync::OnceLock::new(),
        };
        std::sync::Arc::new(FileText { path: self.path.clone(), len: self.len, digest: self.digest, text })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// The text's length in bytes, as the cache knows it
    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Its content's SHA-256
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }

    /// Whether the file was read for the text already (or the text was held from the start)
    pub fn is_read(&self) -> bool {
        self.text.get().is_some()
    }

    /// The text, when it is held already (nothing is read)
    pub fn peek(&self) -> Option<&std::sync::Arc<[u8]>> {
        self.text.get()?.as_ref()
    }

    /// Whether the file was read for the text and gave none: it could not be read, or held another content by then (a
    /// file edited since its bytecode was taken)
    pub fn is_lost(&self) -> bool {
        matches!(self.text.get(), Some(None))
    }

    /// The text: read from the file the first time it is asked for, and kept. None when the file cannot be read then or
    /// no longer holds the text of this length and digest (a file edited since its bytecode was taken): what the file
    /// holds instead is never given as this text.
    pub fn bytes(&self) -> Option<&std::sync::Arc<[u8]>> {
        self.text
            .get_or_init(|| {
                TEXT_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let bytes = std::fs::read(&*self.path).ok()?;
                count_source_read(bytes.len());
                let same = bytes.len() as u64 == self.len && crate::lua::modules::sha256(&bytes) == self.digest;
                same.then(|| crate::alloc::long_lived(|| std::sync::Arc::from(bytes.into_boxed_slice())))
            })
            .as_ref()
    }
}

impl std::fmt::Debug for FileText {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.debug_struct("FileText").field("path", &self.path).field("len", &self.len).field("read", &self.is_read()).finish()
    }
}

/// Whether `path` is a file (a stamp that is not a directory's).
pub fn is_file(path: &Path) -> bool {
    stamp(path).is_some_and(|stamp| !stamp.directory)
}

/// Whether two existing paths identify the same file (`Some(true)`), distinct files (`Some(false)`),
/// or could not both be queried for file identity (`None`).
pub(crate) fn same_file_checked(left: &Path, right: &Path) -> Option<bool> {
    Some(file_id(left)? == file_id(right)?)
}

/// Whether two existing paths identify the same file, including links and differently spelled paths. A path that cannot
/// be read has no identity, so it is never the same file as anything.
pub(crate) fn same_file(left: &Path, right: &Path) -> bool {
    same_file_checked(left, right) == Some(true)
}

/// The device and inode that name the file `path` ends at (links followed).
#[cfg(unix)]
pub(crate) fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// The volume and file index that name the file `path` ends at (links followed).
#[cfg(windows)]
pub(crate) fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    /// Windows' BY_HANDLE_FILE_INFORMATION; only the volume and the index are read.
    #[repr(C)]
    #[derive(Default)]
    struct Information {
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
    unsafe extern "system" {
        fn GetFileInformationByHandle(file: *mut std::ffi::c_void, information: *mut Information) -> i32;
    }
    const NO_ACCESS: u32 = 0;
    const SHARE_READ_WRITE_DELETE: u32 = 0b111;
    // Query identity without requesting data access or preventing a worker from keeping its file open.
    let file = std::fs::OpenOptions::new().access_mode(NO_ACCESS).share_mode(SHARE_READ_WRITE_DELETE).open(path).ok()?;
    let mut information = Information::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
        return None;
    }
    let index = (u64::from(information.index_high) << 32) | u64::from(information.index_low);
    Some((u64::from(information.volume), index))
}

/// Without an inode or a file index, the canonical path is the best identity there is.
#[cfg(not(any(unix, windows)))]
fn file_id(path: &Path) -> Option<std::path::PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// What a thread's engine read from disk while it was noted (record/prepare.rs runs a recording up to
/// its harness's checkpoint ahead of the job and checks, when the job comes, that what it read then
/// is as it is now): each path's stamp when it was read (None: it was missing), each listing's names,
/// and why a read cannot be checked this way (an image, a failed fetch).
#[derive(Default)]
pub struct Noted {
    files: Vec<(std::path::PathBuf, Option<Stamp>)>,
    strict_files: Vec<(std::path::PathBuf, FileStamp)>,
    listings: Vec<(std::path::PathBuf, Option<Vec<std::ffi::OsString>>)>,
    unchecked: Option<String>,
}

thread_local! {
    static NOTING: std::cell::RefCell<Option<Noted>> = const { std::cell::RefCell::new(None) };
    /// The first read since [`forget_unchecked`] that a prepared run could not check, noted or not
    static UNCHECKED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Why this thread's engine read something a prepared run could not check since [`forget_unchecked`]
/// (a run that did so before its checkpoint cannot be prepared: record/prepare.rs would fail alike).
pub fn unchecked() -> Option<String> {
    UNCHECKED.with(|unchecked| unchecked.try_borrow().ok().and_then(|why| why.clone()))
}

/// Starts [`unchecked`] over (a `ree serve` worker, before each job).
pub fn forget_unchecked() {
    UNCHECKED.with(|unchecked| {
        if let Ok(mut why) = unchecked.try_borrow_mut() {
            *why = None;
        }
    });
}

/// Notes this thread's reads ([`note`], [`note_listing`], [`note_unchecked`]) until [`stop_noting`].
pub fn start_noting() {
    NOTING.with(|noting| *noting.borrow_mut() = Some(Noted::default()));
}

/// What this thread read since [`start_noting`] (each path once: a path read twice with two stamps
/// changed while it was read, which cannot be checked).
pub fn stop_noting() -> Noted {
    let mut noted = NOTING.with(|noting| noting.borrow_mut().take()).unwrap_or_default();
    crate::sort::by(&mut noted.files, |a, b| a.0.cmp(&b.0));
    if noted.files.windows(2).any(|pair| pair[0].0 == pair[1].0 && pair[0].1 != pair[1].1) && noted.unchecked.is_none() {
        noted.unchecked = Some("a file changed while it was read".into());
    }
    noted.files.dedup_by(|a, b| a.0 == b.0);
    crate::sort::by(&mut noted.strict_files, |a, b| a.0.cmp(&b.0));
    if noted.strict_files.windows(2).any(|pair| pair[0].0 == pair[1].0 && pair[0].1 != pair[1].1) && noted.unchecked.is_none() {
        noted.unchecked = Some("a source file changed while it was read".into());
    }
    noted.strict_files.dedup_by(|a, b| a.0 == b.0);
    crate::sort::by(&mut noted.listings, |a, b| a.0.cmp(&b.0));
    noted.listings.dedup_by(|a, b| a.0 == b.0);
    noted
}

fn noting(f: impl FnOnce(&mut Noted)) {
    NOTING.with(|noting| {
        if let Ok(mut noting) = noting.try_borrow_mut() {
            if let Some(noted) = noting.as_mut() {
                f(noted);
            }
        }
    });
}

pub(crate) fn is_noting() -> bool {
    NOTING.with(|noting| noting.try_borrow().is_ok_and(|noting| noting.is_some()))
}

/// Notes that this thread's engine read file `path` (or found it missing, or checked whether it is
/// there) as it is now.
pub fn note(path: &Path) {
    if is_noting() {
        let stamp = stamp(path);
        noting(|noted| noted.files.push((path.to_path_buf(), stamp)));
    }
}

/// Notes that this thread's engine read file `path` with an already-queried [`Stamp`], avoiding a
/// second `GetFileAttributesExW` / `stat` syscall when the caller already stamped the file.
pub fn note_stamp(path: &Path, stamp: Option<Stamp>) {
    if is_noting() {
        noting(|noted| noted.files.push((path.to_path_buf(), stamp)));
    }
}

/// Notes that this thread's engine read a source file `path` under a verified [`FileStamp`].
/// If strict identity could not be established, marks the prepared checkpoint unchecked so it is
/// never reused across equal-length / restored-mtime replacements.
pub(crate) fn note_strict_source(path: &Path, stamp: Option<FileStamp>) {
    if is_noting() {
        match stamp.filter(FileStamp::strict) {
            Some(full) => noting(|noted| noted.strict_files.push((path.to_path_buf(), full))),
            None => note_unchecked("a source file's verified identity could not be established"),
        }
    }
}

/// Notes that this thread's engine listed directory `path` as it is now.
pub fn note_listing(path: &Path) {
    if is_noting() {
        let names = listing(path);
        noting(|noted| noted.listings.push((path.to_path_buf(), names)));
    }
}

/// Notes that this thread's engine read something whose sameness later cannot be checked.
pub fn note_unchecked(why: &str) {
    UNCHECKED.with(|unchecked| {
        if let Ok(mut unchecked) = unchecked.try_borrow_mut() {
            unchecked.get_or_insert_with(|| why.to_string());
        }
    });
    noting(|noted| {
        noted.unchecked.get_or_insert_with(|| why.to_string());
    });
}

fn listing(path: &Path) -> Option<Vec<std::ffi::OsString>> {
    let mut names: Vec<std::ffi::OsString> = std::fs::read_dir(path).ok()?.map(|entry| entry.map(|entry| entry.file_name())).collect::<Result<_, _>>().ok()?;
    crate::sort::ord(&mut names);
    Some(names)
}

impl Noted {
    /// What differs from what was read (None: every file and listing is as it was then). Checks
    /// noted files and directory listings in parallel on rayon so large prepared projects do not
    /// pay sequential per-file stat latency.
    pub fn changed(&self) -> Option<String> {
        use rayon::prelude::*;
        if let Some(why) = &self.unchecked {
            return Some(why.clone());
        }
        let ((file_changed, strict_changed), listing_changed) = rayon::join(
            || {
                rayon::join(
                    || self.files.par_iter().find_any(|(path, was)| stamp(path) != *was).map(|(path, _)| format!("{} changed", path.display())),
                    || self.strict_files.par_iter().find_any(|(path, was)| file_stamp(path) != Some(*was)).map(|(path, _)| format!("{} changed", path.display())),
                )
            },
            || self.listings.par_iter().find_any(|listing| listing.1 != crate::files::listing(&listing.0)).map(|(path, _)| format!("{}'s entries changed", path.display())),
        );
        file_changed.or(strict_changed).or(listing_changed)
    }

    /// How many files and listings it holds.
    pub fn len(&self) -> usize {
        self.files.len() + self.listings.len()
    }
}

/// Writes `bytes` to `path` whole or not at all: to a temporary file of its own beside it (named by
/// the process and a count, so a service's workers writing the same cache file at once never share
/// one), then renamed over it.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{}-{count}.tmp", std::process::id()));
    let temporary = std::path::PathBuf::from(name);
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "bundles")]
    #[test]
    fn file_identity_distinguishes_copies_from_hard_links() {
        let root = std::env::temp_dir().join(format!("ree-file-id-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("file");
        let link = root.join("link");
        let copy = root.join("copy");
        std::fs::write(&file, "same content").unwrap();
        std::fs::hard_link(&file, &link).unwrap();
        std::fs::copy(&file, &copy).unwrap();
        assert!(super::same_file(&file, &link));
        assert!(!super::same_file(&file, &copy));
        assert!(!super::same_file(&file, &root.join("missing")));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A file's whole stamp is the same from the path, from the open file and from its directory's listing, and it moves
    /// with the file's content even when the length and the modification time are put back.
    #[test]
    fn a_file_stamp_is_the_same_by_path_handle_and_listing_and_moves_with_the_content() {
        let root = std::env::temp_dir().join(format!("ree-file-stamp-{}-{}", std::process::id(), super::now_ticks()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let file = root.join("a.luau");
        std::fs::write(&file, b"return 1").unwrap();
        let by_path = super::file_stamp(&file).expect("a stamp");
        assert_eq!(by_path.len, 8);
        assert_eq!(super::stamp_of(&std::fs::File::open(&file).unwrap()), Some(by_path));
        assert_eq!(super::stamp(&file).map(|plain| (plain.len, plain.modified)), Some((by_path.len, by_path.modified)), "the two stamps agree on what both hold");
        assert!(super::file_stamp(&root).is_none(), "a directory has no file stamp");
        assert!(super::file_stamp(&root.join("missing")).is_none());
        let before = super::now_ticks();
        let read = super::read_stamped(&file).unwrap();
        assert_eq!((read.bytes.as_slice(), read.stamp), (&b"return 1"[..], Some(by_path)));
        // the stamp's age is measured from the read's start: a file written just now is not settled, however long the
        // reader takes afterwards (a compile, a wait for a processor) before it asks
        assert!(read.started >= before && read.started <= super::now_ticks(), "the clock is read with the read");
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(by_path.settled_at(super::now_ticks()) || !by_path.strict(), "(by now the stamp is older than the settle time)");
        // (the read above began when it did: this thread may have waited for a processor between the write and the read)
        assert_eq!(read.settled(), by_path.settled_at(read.started), "a read is judged by when it began");
        let settles = by_path.modified.max(by_path.changed) + super::FileStamp::SETTLE;
        let fresh = super::StampedRead { bytes: Vec::new(), stamp: Some(by_path), started: settles };
        assert!(!fresh.settled(), "a pause after the read never settles a stamp that was fresh when the read began");
        let late = super::StampedRead { bytes: Vec::new(), stamp: Some(by_path), started: settles + 1 };
        assert!(late.settled(), "a read that began after the settle time answers for the content");
        assert!(!super::StampedRead { stamp: None, ..late }.settled(), "a read whose stamp moved never does");
        #[cfg(windows)]
        {
            let listed = super::list_directory(&root).expect("a listing");
            let mut names: Vec<(&str, super::EntryKind)> = listed.iter().map(|entry| (entry.name.as_str(), entry.kind)).collect();
            names.sort();
            assert_eq!(names, [("a.luau", super::EntryKind::File), ("sub", super::EntryKind::Directory)]);
            let entry = listed.iter().find(|entry| entry.name == "a.luau").unwrap();
            assert_eq!(entry.plain, super::stamp(&file));
            if by_path.strict() {
                assert_eq!(entry.stamp, Some(by_path), "the listing's stamp is the file's");
            }
            // (the other way of listing gives the same names, kinds, lengths and times, and no strict stamp)
            let found = super::list_by_find(&root).expect("a listing");
            let mut found: Vec<(&str, super::EntryKind, Option<super::Stamp>, bool)> = found.iter().map(|entry| (entry.name.as_str(), entry.kind, entry.plain, entry.stamp.is_some())).collect();
            found.sort_by_key(|entry| entry.0);
            assert_eq!(found, [("a.luau", super::EntryKind::File, super::stamp(&file), false), ("sub", super::EntryKind::Directory, super::stamp(&root.join("sub")), false)]);
        }
        // a same-length edit with the modification time put back: the change time tells (where a system keeps one)
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(&file, b"return 2").unwrap();
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(modified).unwrap();
        let after = super::file_stamp(&file).expect("a stamp");
        assert_eq!((after.len, after.modified), (by_path.len, by_path.modified), "the length and the modification time are as before");
        if by_path.strict() {
            assert_ne!(after.changed, by_path.changed, "the change time moved");
        }
        // another file in its place has another id
        std::fs::write(root.join("b.luau"), b"return 1").unwrap();
        std::fs::remove_file(&file).unwrap();
        std::fs::rename(root.join("b.luau"), &file).unwrap();
        let replaced = super::file_stamp(&file).expect("a stamp");
        if by_path.strict() {
            assert_ne!(replaced.file, by_path.file);
        }
        // settled: both times more than the settle time before now
        let latest = replaced.modified.max(replaced.changed);
        assert!(replaced.settled_at(latest + super::FileStamp::SETTLE + 1));
        assert!(!replaced.settled_at(latest + super::FileStamp::SETTLE));
        // (a few tries: this thread may wait for a processor past the settle time between the write and the look)
        let fresh = (0..50).any(|_| {
            std::fs::write(&file, b"return 4").unwrap();
            super::file_stamp(&file).is_some_and(|stamp| !stamp.settled_at(super::now_ticks()))
        });
        assert!(fresh, "a file written just now is not settled");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A deferred text reads its file when first asked, once.
    #[test]
    fn a_deferred_text_reads_its_file_once_when_asked() {
        let file = std::env::temp_dir().join(format!("ree-file-text-{}-{}", std::process::id(), super::now_ticks()));
        std::fs::write(&file, b"return 3").unwrap();
        let digest = crate::lua::modules::sha256(b"return 3");
        let text = super::FileText::deferred(&file.to_string_lossy(), 8, digest);
        assert!(!text.is_read() && text.peek().is_none());
        assert_eq!(text.len(), 8);
        let before = super::source_bytes_read();
        assert_eq!(text.bytes().map(|bytes| bytes.to_vec()), Some(b"return 3".to_vec()));
        assert_eq!(super::source_bytes_read() - before, 8, "the read is counted");
        assert_eq!(text.copied().peek().map(|bytes| bytes.to_vec()), Some(b"return 3".to_vec()), "a copy holds the text read");
        // another text of the same length in the file: not this text
        std::fs::write(&file, b"return 4").unwrap();
        assert_eq!(text.bytes().map(|bytes| bytes.to_vec()), Some(b"return 3".to_vec()), "kept: the file is not read again");
        let edited = super::FileText::deferred(&file.to_string_lossy(), 8, digest);
        assert!(!edited.is_lost(), "(not read yet)");
        assert!(edited.bytes().is_none() && edited.peek().is_none(), "the file holds another text now: it is never given as this one");
        assert!(edited.is_read() && edited.is_lost());
        // (lost from then on, also when the file holds the text again: one answer, whenever it is asked)
        std::fs::write(&file, b"return 3").unwrap();
        assert!(edited.bytes().is_none() && edited.is_lost());
        assert!(edited.copied().is_lost(), "a copy is lost as well");
        std::fs::remove_file(&file).unwrap();
        assert!(super::FileText::deferred(&file.to_string_lossy(), 8, digest).bytes().is_none(), "a file that is gone has no text");
        let held = super::FileText::held(&file.to_string_lossy(), digest, std::sync::Arc::from(&b"return 3"[..]));
        assert_eq!((held.len(), held.is_read(), held.bytes().map(|bytes| bytes.to_vec())), (8, true, Some(b"return 3".to_vec())));
    }

    #[test]
    fn a_stamp_changes_with_the_file() {
        let file = std::env::temp_dir().join(format!("ree-stamp-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        assert!(super::stamp(&file).is_none());
        std::fs::write(&file, b"one").unwrap();
        let first = super::stamp(&file).unwrap();
        assert_eq!((first.len, first.directory), (3, false));
        assert!(super::is_file(&file));
        std::fs::write(&file, b"three").unwrap();
        assert_ne!(super::stamp(&file).unwrap(), first);
        assert!(super::stamp(&std::env::temp_dir()).unwrap().directory);
        let listed = std::fs::read_dir(file.parent().unwrap()).unwrap().flatten().find(|entry| entry.path() == file).unwrap();
        assert_eq!(super::entry_stamp(&listed), super::stamp(&file), "a listing's stamp is the file's");
        std::fs::remove_file(&file).unwrap();
    }
}

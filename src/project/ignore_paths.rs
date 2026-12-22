//! A Rojo project's `globIgnorePaths`: what a mount of the project leaves out, as `rojo build` 7.6.1 leaves it out (measured
//! against its builds of 100 projects over one tree, 12 of which Rojo refuses beside a project of each kind inside a mounted
//! folder; tests.rs `rojo_glob_ignore_paths_leave_out_what_rojo_leaves_out`):
//!
//! - A glob is matched with the path of each entry a directory lists, a file or a folder, from the project file's folder on
//!   (`src/a.luau`): an entry that matches makes nothing, nor does anything below it. `src/dir` leaves the folder out;
//!   `src/dir/**` and `**/dir/**` leave out what is in it and keep the folder, empty.
//! - Only listed entries are asked about. What Rojo opens by path is still read: a `$path`'s own target (a file or a folder), a
//!   directory's init files, `init.meta.json` and `default.project.json`, and the meta file beside a file.
//! - A project inside the project (a directory's `default.project.json`, a `*.project.json` beside other files or named by a
//!   `$path`) is matched by the outer project's globs and by its own, its own from its own folder on; its globs end with it.
//! - The path is the one Rojo walks, as the `$path`s spell it: `../shared/a.luau` below `"$path": "../shared"`, `src/./a.luau`
//!   below `"src/."`; a `./` in front is dropped. A path that does not start with the project's folder (an absolute `$path`
//!   outside it) is matched by none of its globs.

use std::{path::Path, rc::Rc, sync::Arc};

/// The globs of a project file's `globIgnorePaths` (`list`: its strings, None when it is not a list of strings), or why Rojo
/// refuses the project
pub(crate) fn globs(list: Option<Vec<&str>>) -> Result<Vec<Arc<Glob>>, String> {
    let list = list.ok_or("globIgnorePaths: not a list of strings")?;
    list.into_iter().map(|pattern| Glob::new(pattern).map(Arc::new).map_err(|reason| format!("globIgnorePaths: error parsing glob '{pattern}': {reason}"))).collect()
}

/// [`globs`] of a project file read as JSON; none when it names none
pub(crate) fn project_globs(project: &serde_json::Value) -> Result<Vec<Arc<Glob>>, String> {
    match project.get("globIgnorePaths") {
        Some(list) => globs(list.as_array().and_then(|list| list.iter().map(serde_json::Value::as_str).collect())),
        None => Ok(Vec::new()),
    }
}

/// A glob as a mount meets it below one folder
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct IgnoreRule {
    glob: Arc<Glob>,
    /// The folder's path on disk, `/`-separated
    root: String,
    /// The folder's path from the project file's folder on, up to the separator before a name: "", "src/", "../shared/"
    prefix: String,
}

impl IgnoreRule {
    /// The rule of `glob` in the folder of its project file
    pub(crate) fn of_project(glob: Arc<Glob>, folder: &str) -> IgnoreRule {
        IgnoreRule { glob, root: folder.to_string(), prefix: String::new() }
    }

    /// The rule of `glob`, whose project file's folder is `base`, below the folder Rojo reaches as `folder` (the project files'
    /// own spelling); None below a folder whose path does not start with `base`
    pub(crate) fn spelled(glob: Arc<Glob>, base: &Path, folder: &Path) -> Option<IgnoreRule> {
        let entry = folder.join("x");
        let prefix = up_to_name(entry.strip_prefix(base).ok()?);
        Some(IgnoreRule { glob, root: String::new(), prefix })
    }

    /// The rule as it is where its folder is at `root`
    pub(crate) fn at(mut self, root: &str) -> IgnoreRule {
        self.root = root.to_string();
        self
    }

    /// Whether `directory` sits at or below this rule's `root`
    #[inline]
    fn matches_directory(&self, directory: &str) -> bool {
        match directory.strip_prefix(self.root.as_str()) {
            Some("") => true,
            Some(rest) => rest.starts_with('/'),
            None => false,
        }
    }

    /// The path of `directory` from the project file's folder on, as [`IgnoreRule::prefix`] spells it
    fn prefix_of(&self, directory: &str) -> Option<String> {
        match directory.strip_prefix(self.root.as_str())? {
            "" => Some(self.prefix.clone()),
            rest => rest.strip_prefix('/').map(|rest| format!("{}{rest}/", self.prefix)),
        }
    }
}

/// `rules` as they are below folder `target`, which a project file in `folder` reaches by the relative `$path` `path`
pub(crate) fn along(rules: &[IgnoreRule], folder: &str, path: &Path, target: &str) -> Rc<[IgnoreRule]> {
    rules
        .iter()
        .filter_map(|rule| {
            let before = rule.prefix_of(folder)?;
            let mut prefix = up_to_name(&Path::new(&before).join(path).join("x"));
            // (what is in front of a path that starts at the base is not part of it: Path::strip_prefix)
            while before.is_empty() && prefix.starts_with("./") {
                prefix.drain(..2);
            }
            Some(IgnoreRule { glob: rule.glob.clone(), root: target.to_string(), prefix })
        })
        .collect()
}

/// The text of `entry`, a path whose last name is one character, up to that name, as globset matches a path
fn up_to_name(entry: &Path) -> String {
    let mut text = entry.to_string_lossy().into_owned();
    text.pop();
    if cfg!(windows) { text.replace('\\', "/") } else { text }
}

/// One rule specialized for entries of a single directory (avoiding prefix string allocation and
/// concatenation whenever the glob only inspects the entry name or can be pruned against the prefix)
enum DirRule<'a> {
    /// Entry name ends with `bytes` (`*.luau`, `**/*.spec.luau` with no `/` in suffix)
    EntrySuffix(&'a [u8]),
    /// Entry name equals `bytes` (`**/README.md` with no `/`, or exact path matching directory prefix)
    EntryExact(&'a [u8]),
    /// General path check: appends entry onto `path[..length]` and runs `glob.matches_with`
    Full(&'a Glob, String, usize),
}

/// Reusable scratch buffers for Tier-3 general NFA matching (zero per-call heap allocations)
#[derive(Default)]
struct MatchScratch {
    now: Vec<usize>,
    next: Vec<usize>,
    seen: Vec<usize>,
    waiting: Vec<usize>,
}

/// Which entries of one directory its rules leave out
pub(crate) struct LeftOut<'a> {
    /// True when at least one rule already matches every entry in this directory (`**`, `src/dir/**`, `**/dir/**`)
    always: bool,
    /// Specialized rules that can still match entries of this directory
    rules: Vec<DirRule<'a>>,
    /// Reusable scratch for large general NFA patterns (`steps.len() >= 64`)
    scratch: MatchScratch,
}

impl<'a> LeftOut<'a> {
    pub(crate) fn new(rules: &'a [IgnoreRule], directory: &str) -> LeftOut<'a> {
        let mut dir_rules = Vec::with_capacity(rules.len());
        for rule in rules {
            match &rule.glob.compiled {
                Compiled::Any => {
                    if rule.matches_directory(directory) {
                        return LeftOut { always: true, rules: Vec::new(), scratch: MatchScratch::default() };
                    }
                }
                Compiled::Suffix { bytes, entry_only: true } => {
                    if rule.matches_directory(directory) {
                        dir_rules.push(DirRule::EntrySuffix(bytes));
                    }
                }
                Compiled::FolderExact { bytes, entry_only: true } => {
                    if rule.matches_directory(directory) {
                        dir_rules.push(DirRule::EntryExact(bytes));
                    }
                }
                _ => {
                    let Some(prefix) = rule.prefix_of(directory) else { continue };
                    let prefix_bytes = prefix.as_bytes();
                    match &rule.glob.compiled {
                        Compiled::Prefix(p) => {
                            if prefix_bytes.starts_with(p) {
                                return LeftOut { always: true, rules: Vec::new(), scratch: MatchScratch::default() };
                            }
                            if prefix_bytes.len() >= p.len() {
                                continue;
                            }
                            let length = prefix.len();
                            dir_rules.push(DirRule::Full(&rule.glob, prefix, length));
                        }
                        Compiled::FolderPrefix(p) => {
                            if matches_folder_prefix(p, prefix_bytes) {
                                return LeftOut { always: true, rules: Vec::new(), scratch: MatchScratch::default() };
                            }
                            let length = prefix.len();
                            dir_rules.push(DirRule::Full(&rule.glob, prefix, length));
                        }
                        Compiled::Exact(lit) => {
                            let Some(rest) = lit.strip_prefix(prefix_bytes) else { continue };
                            if !rest.contains(&b'/') {
                                dir_rules.push(DirRule::EntryExact(rest));
                            }
                        }
                        Compiled::PrefixSuffix { prefix: p, .. } => {
                            let common = prefix_bytes.len().min(p.len());
                            if prefix_bytes[..common] != p[..common] {
                                continue;
                            }
                            let length = prefix.len();
                            dir_rules.push(DirRule::Full(&rule.glob, prefix, length));
                        }
                        _ => {
                            let length = prefix.len();
                            dir_rules.push(DirRule::Full(&rule.glob, prefix, length));
                        }
                    }
                }
            }
        }
        LeftOut { always: false, rules: dir_rules, scratch: MatchScratch::default() }
    }

    #[inline]
    pub(crate) fn has(&mut self, entry: &str) -> bool {
        if self.always {
            return true;
        }
        let entry_bytes = entry.as_bytes();
        let scratch = &mut self.scratch;
        for rule in &mut self.rules {
            let matched = match rule {
                DirRule::EntrySuffix(suffix) => entry_bytes.ends_with(suffix),
                DirRule::EntryExact(exact) => entry_bytes == *exact,
                DirRule::Full(glob, path, length) => {
                    path.truncate(*length);
                    path.push_str(entry);
                    glob.matches_with(path.as_bytes(), scratch)
                }
            };
            if matched {
                return true;
            }
        }
        false
    }
}

/// A glob as Rojo 7.6.1 reads one: globset 0.4.14's `Glob::new`, matched with a whole path, byte by byte. `?` is any byte, `*`
/// any bytes (`/` too), `**` between separators (`a/**/b`, `**/b`) any folders, `/**` at the end what is below, `[a-c]` and
/// `[!a-c]` (`[^a-c]`) one byte, `{a,b}` either. On Windows `\` is `/`; elsewhere it escapes the character after it.
#[derive(Clone, Debug)]
pub(crate) struct Glob {
    pattern: String,
    compiled: Compiled,
}

/// Compiled matcher for a [`Glob`], semantically identical to its Thompson NFA (`emit`).
#[derive(Clone, Debug)]
enum Compiled {
    /// Matches every path (`**`, `*`)
    Any,
    /// Exact byte sequence (`src/dir`)
    Exact(Box<[u8]>),
    /// Ends with `bytes` (`*.luau`, `**/*.spec.luau`); `entry_only` when `bytes` contains no `/`
    Suffix { bytes: Box<[u8]>, entry_only: bool },
    /// Starts with `bytes` (`src/*`, `src/dir/**`)
    Prefix(Box<[u8]>),
    /// Starts with `prefix` and ends with `suffix` (`src/*.luau`, `a**b`)
    PrefixSuffix { prefix: Box<[u8]>, suffix: Box<[u8]> },
    /// `(?:|.*/)<bytes>` (`**/README.md`); `entry_only` when `bytes` contains no `/`
    FolderExact { bytes: Box<[u8]>, entry_only: bool },
    /// `(?:|.*/)<bytes>.*` (`**/dir/**`)
    FolderPrefix(Box<[u8]>),
    /// Zero-allocation bitset NFA for general patterns with fewer than 64 steps
    Bits { steps: Box<[Step]>, eps: Box<[u64]>, start: u64, end_bit: u64 },
    /// General Thompson NFA for patterns with 64 or more steps
    Nfa(Box<[Step]>),
}

impl PartialEq for Glob {
    fn eq(&self, other: &Glob) -> bool {
        self.pattern == other.pattern
    }
}

/// One step of a glob's matcher: what it takes, or where it goes on
#[derive(Clone, Debug)]
enum Step {
    Byte(u8),
    Any,
    Set(Box<[bool; 256]>),
    Jump(usize),
    /// Both ways
    Split(usize, usize),
}

/// A glob's parts (globset's tokens)
enum Part {
    Literal(char),
    /// `?`
    Any,
    /// `*`
    Star,
    /// `**/` in front
    Folders,
    /// `/**` at the end
    Below,
    /// `/**/`
    Between,
    Class { negated: bool, ranges: Vec<(char, char)> },
    Either(Vec<Vec<Part>>),
}

/// Whether `path` matches `(?:|.*/)<prefix>.*`
#[inline]
fn matches_folder_prefix(prefix: &[u8], path: &[u8]) -> bool {
    if path.len() < prefix.len() {
        return false;
    }
    if path.starts_with(prefix) {
        return true;
    }
    let limit = path.len() - prefix.len();
    let mut at = 0;
    while at < limit {
        if path[at] == b'/' && path[at + 1..].starts_with(prefix) {
            return true;
        }
        at += 1;
    }
    false
}

/// Simplifies literal/star/folders/below patterns into a fast slice matcher when algebraically exact
fn compile_fast(parts: &[Part]) -> Option<Compiled> {
    enum Simple {
        Lit(Vec<u8>),
        Star,
        Folders,
    }
    let mut simple: Vec<Simple> = Vec::new();
    let push_bytes = |simple: &mut Vec<Simple>, bytes: &[u8]| match simple.last_mut() {
        Some(Simple::Lit(lit)) => lit.extend_from_slice(bytes),
        _ => simple.push(Simple::Lit(bytes.to_vec())),
    };
    let push_star = |simple: &mut Vec<Simple>| match simple.last_mut() {
        Some(Simple::Star) => {}
        Some(last @ Simple::Folders) => *last = Simple::Star,
        _ => simple.push(Simple::Star),
    };
    for part in parts {
        match part {
            Part::Literal(c) => {
                let mut buf = [0u8; 4];
                push_bytes(&mut simple, c.encode_utf8(&mut buf).as_bytes());
            }
            Part::Star => push_star(&mut simple),
            Part::Folders => match simple.last() {
                Some(Simple::Star | Simple::Folders) => {}
                _ => simple.push(Simple::Folders),
            },
            Part::Below => {
                push_bytes(&mut simple, b"/");
                push_star(&mut simple);
            }
            Part::Any | Part::Between | Part::Class { .. } | Part::Either(_) => return None,
        }
    }
    match simple.as_mut_slice() {
        [] => Some(Compiled::Exact(Box::new([]))),
        [Simple::Star] | [Simple::Folders] => Some(Compiled::Any),
        [Simple::Lit(b)] => Some(Compiled::Exact(std::mem::take(b).into_boxed_slice())),
        [Simple::Star, Simple::Lit(b)] => {
            let bytes = std::mem::take(b).into_boxed_slice();
            let entry_only = !bytes.contains(&b'/');
            Some(Compiled::Suffix { bytes, entry_only })
        }
        [Simple::Lit(b), Simple::Star] => Some(Compiled::Prefix(std::mem::take(b).into_boxed_slice())),
        [Simple::Lit(p), Simple::Star, Simple::Lit(s)] => Some(Compiled::PrefixSuffix {
            prefix: std::mem::take(p).into_boxed_slice(),
            suffix: std::mem::take(s).into_boxed_slice(),
        }),
        [Simple::Folders, Simple::Lit(b)] => {
            let bytes = std::mem::take(b).into_boxed_slice();
            let entry_only = !bytes.contains(&b'/');
            Some(Compiled::FolderExact { bytes, entry_only })
        }
        [Simple::Folders, Simple::Lit(b), Simple::Star] => Some(Compiled::FolderPrefix(std::mem::take(b).into_boxed_slice())),
        _ => None,
    }
}

/// Compiles `steps` into a bitset NFA (`Compiled::Bits`) when `steps.len() < 64`, else `Compiled::Nfa`
fn compile_nfa(steps: Vec<Step>) -> Compiled {
    let end = steps.len();
    if end >= 64 {
        return Compiled::Nfa(steps.into_boxed_slice());
    }
    let mut eps = vec![0u64; end + 1];
    let mut stack = Vec::new();
    for start in 0..=end {
        let mut mask = 0u64;
        let mut visited = 0u64;
        stack.clear();
        let mut cur = Some(start);
        while let Some(step) = cur.or_else(|| stack.pop()) {
            cur = None;
            let bit = 1u64 << step;
            if visited & bit != 0 {
                continue;
            }
            visited |= bit;
            match steps.get(step) {
                Some(Step::Jump(to)) => cur = Some(*to),
                Some(Step::Split(a, b)) => {
                    cur = Some(*a);
                    stack.push(*b);
                }
                _ => mask |= bit,
            }
        }
        eps[start] = mask;
    }
    let start = eps[0];
    let end_bit = 1u64 << end;
    Compiled::Bits { steps: steps.into_boxed_slice(), eps: eps.into_boxed_slice(), start, end_bit }
}

impl Glob {
    /// Why globset refuses the pattern, in its words
    pub(crate) fn new(pattern: &str) -> Result<Glob, String> {
        let mut parser = Parser { open: vec![Vec::new()], chars: pattern.chars().peekable(), last: None, before: None };
        parser.parse()?;
        let parts = match parser.open.len() {
            1 => parser.open.pop().unwrap_or_default(),
            _ => return Err("unclosed alternate group; missing '}' (maybe escape '{' with '[{]'?)".to_string()),
        };
        let compiled = if let Some(fast) = compile_fast(&parts) {
            fast
        } else {
            let mut steps = Vec::new();
            match parts.as_slice() {
                // (the whole glob `**`: everything)
                [Part::Folders] => star(&mut steps),
                parts => emit(parts, &mut steps),
            }
            compile_nfa(steps)
        };
        Ok(Glob { pattern: pattern.to_string(), compiled })
    }

    /// Whether the glob matches the whole `path` (every step it can be at is followed at once: no backtracking)
    #[cfg(test)]
    #[inline]
    pub(crate) fn matches(&self, path: &[u8]) -> bool {
        let mut scratch = MatchScratch::default();
        self.matches_with(path, &mut scratch)
    }

    #[inline]
    fn matches_with(&self, path: &[u8], scratch: &mut MatchScratch) -> bool {
        match &self.compiled {
            Compiled::Any => true,
            Compiled::Exact(lit) => path == &**lit,
            Compiled::Suffix { bytes, .. } => path.ends_with(bytes),
            Compiled::Prefix(prefix) => path.starts_with(prefix),
            Compiled::PrefixSuffix { prefix, suffix } => path.len() >= prefix.len() + suffix.len() && path.starts_with(prefix) && path.ends_with(suffix),
            Compiled::FolderExact { bytes, .. } => path == &**bytes || (path.len() > bytes.len() && path.ends_with(bytes) && path[path.len() - bytes.len() - 1] == b'/'),
            Compiled::FolderPrefix(prefix) => matches_folder_prefix(prefix, path),
            Compiled::Bits { steps, eps, start, end_bit } => {
                let mut active = *start;
                for &byte in path {
                    let mut next = 0u64;
                    let mut m = active & !*end_bit;
                    while m != 0 {
                        let s = m.trailing_zeros() as usize;
                        m &= m - 1;
                        let taken = match &steps[s] {
                            Step::Byte(wanted) => *wanted == byte,
                            Step::Any => true,
                            Step::Set(set) => set[byte as usize],
                            _ => false,
                        };
                        if taken {
                            next |= eps[s + 1];
                        }
                    }
                    active = next;
                    if active == 0 {
                        return false;
                    }
                }
                active & *end_bit != 0
            }
            Compiled::Nfa(steps) => matches_nfa(steps, path, scratch),
        }
    }
}

/// Thompson NFA evaluation using reusable scratch buffers (no backtracking, zero per-call allocs after warmup)
fn matches_nfa(steps: &[Step], path: &[u8], scratch: &mut MatchScratch) -> bool {
    let end = steps.len();
    let need = end + 1;
    scratch.now.clear();
    scratch.next.clear();
    if scratch.seen.len() < need {
        scratch.seen.resize(need, usize::MAX);
    }
    scratch.seen[..need].fill(usize::MAX);
    follow(steps, 0, 0, &mut scratch.now, &mut scratch.seen, &mut scratch.waiting);
    for (index, &byte) in path.iter().enumerate() {
        scratch.next.clear();
        for &step in &scratch.now {
            let taken = match steps.get(step) {
                Some(Step::Byte(wanted)) => *wanted == byte,
                Some(Step::Any) => true,
                Some(Step::Set(set)) => set[byte as usize],
                _ => false,
            };
            if taken {
                follow(steps, step + 1, index + 1, &mut scratch.next, &mut scratch.seen, &mut scratch.waiting);
            }
        }
        std::mem::swap(&mut scratch.now, &mut scratch.next);
        if scratch.now.is_empty() {
            return false;
        }
    }
    scratch.now.contains(&end)
}

/// Adds the steps that take a byte (or the end) `step` is or leads to, each once for the path's `index` (without
/// recursion: a pattern can be longer than any stack)
fn follow(steps: &[Step], step: usize, index: usize, at: &mut Vec<usize>, seen: &mut [usize], waiting: &mut Vec<usize>) {
    waiting.clear();
    let mut next = Some(step);
    while let Some(step) = next.or_else(|| waiting.pop()) {
        next = None;
        if std::mem::replace(&mut seen[step], index) == index {
            continue;
        }
        match steps.get(step) {
            Some(Step::Jump(to)) => next = Some(*to),
            Some(Step::Split(a, b)) => {
                next = Some(*a);
                waiting.push(*b);
            }
            _ => at.push(step),
        }
    }
}

/// `.*`
fn star(steps: &mut Vec<Step>) {
    let start = steps.len();
    steps.extend([Step::Split(start + 1, start + 3), Step::Any, Step::Jump(start)]);
}

/// `(?:|.*/)`
fn folders(steps: &mut Vec<Step>) {
    let start = steps.len();
    steps.push(Step::Split(0, 0));
    star(steps);
    steps.push(Step::Byte(b'/'));
    steps[start] = Step::Split(start + 1, steps.len());
}

fn emit(parts: &[Part], steps: &mut Vec<Step>) {
    for part in parts {
        match part {
            Part::Literal(c) => steps.extend(c.encode_utf8(&mut [0; 4]).bytes().map(Step::Byte)),
            Part::Any => steps.push(Step::Any),
            Part::Star => star(steps),
            Part::Folders => folders(steps),
            Part::Below => {
                steps.push(Step::Byte(b'/'));
                star(steps);
            }
            Part::Between => {
                steps.push(Step::Byte(b'/'));
                folders(steps);
            }
            Part::Class { negated, ranges } => {
                let mut set = Box::new([*negated; 256]);
                // (globset writes a class's characters out as their bytes: `[é]` is either byte of é, and a range runs from its
                // first character's last byte to its last character's first)
                for &(first, last) in ranges {
                    let (mut low, mut high) = ([0; 4], [0; 4]);
                    let low = first.encode_utf8(&mut low).as_bytes();
                    let high = last.encode_utf8(&mut high).as_bytes();
                    if first == last {
                        low.iter().for_each(|&byte| set[byte as usize] = !negated);
                        continue;
                    }
                    let (&from, &to) = (&low[low.len() - 1], &high[0]);
                    low[..low.len() - 1].iter().chain(&high[1..]).chain([from..=to].into_iter().flatten().collect::<Vec<u8>>().iter()).for_each(|&byte| set[byte as usize] = !negated);
                }
                steps.push(Step::Set(set));
            }
            Part::Either(groups) => {
                // (an empty one is none: `{,a}` is `a`)
                let groups: Vec<&Vec<Part>> = groups.iter().filter(|group| !group.is_empty()).collect();
                let mut ends = Vec::new();
                for (index, group) in groups.iter().enumerate() {
                    let start = steps.len();
                    if index + 1 < groups.len() {
                        steps.push(Step::Split(0, 0));
                    }
                    emit(group, steps);
                    if index + 1 < groups.len() {
                        ends.push(steps.len());
                        steps.push(Step::Jump(0));
                        steps[start] = Step::Split(start + 1, steps.len());
                    }
                }
                let end = steps.len();
                ends.into_iter().for_each(|jump| steps[jump] = Step::Jump(end));
            }
        }
    }
}

/// globset 0.4.14's reading of a pattern
struct Parser<'a> {
    /// The parts read so far, then those of each alternative of the group being read
    open: Vec<Vec<Part>>,
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    /// The character read last, and the one before it
    last: Option<char>,
    before: Option<char>,
}

impl Parser<'_> {
    fn next(&mut self) -> Option<char> {
        self.before = self.last;
        self.last = self.chars.next();
        self.last
    }

    fn push(&mut self, part: Part) {
        if let Some(parts) = self.open.last_mut() {
            parts.push(part);
        }
    }

    fn parse(&mut self) -> Result<(), String> {
        while let Some(c) = self.next() {
            match c {
                '?' => self.push(Part::Any),
                '*' => self.stars(),
                '[' => self.class()?,
                '{' if self.open.len() > 1 => return Err("nested alternate groups are not allowed".to_string()),
                '{' => self.open.push(Vec::new()),
                // (a `}` without a `{` is nothing)
                '}' => {
                    let groups = self.open.split_off(1);
                    self.push(Part::Either(groups));
                }
                ',' if self.open.len() > 1 => self.open.push(Vec::new()),
                '\\' if std::path::is_separator('\\') => self.push(Part::Literal('/')),
                '\\' => match self.next() {
                    Some(c) => self.push(Part::Literal(c)),
                    None => return Err("dangling '\\'".to_string()),
                },
                c => self.push(Part::Literal(c)),
            }
        }
        Ok(())
    }

    fn stars(&mut self) {
        let before = self.before;
        if self.chars.peek() != Some(&'*') {
            return self.push(Part::Star);
        }
        self.next();
        let following = self.chars.peek().copied();
        let first = self.open.last().is_none_or(Vec::is_empty);
        if first && following.is_none_or(std::path::is_separator) {
            self.push(Part::Folders);
            self.next();
            return;
        }
        let in_group = self.open.len() > 1;
        // (`**` not between separators is two `*`)
        if !first && (before.is_some_and(std::path::is_separator) || in_group && matches!(before, Some(',' | '{'))) {
            let end = following.is_none() || in_group && matches!(following, Some(',' | '}'));
            if end || following.is_some_and(std::path::is_separator) {
                // (what is before it is the separator, or a `**/` before that one, which this one adds nothing to)
                if let Some(parts) = self.open.last_mut() {
                    match parts.pop() {
                        Some(part @ (Part::Folders | Part::Below)) => parts.push(part),
                        _ => parts.push(if end { Part::Below } else { Part::Between }),
                    }
                }
                if !in_group || !end {
                    self.next();
                }
                return;
            }
        }
        self.push(Part::Star);
        self.push(Part::Star);
    }

    fn class(&mut self) -> Result<(), String> {
        let negated = matches!(self.chars.peek(), Some('!' | '^'));
        if negated {
            self.next();
        }
        let mut ranges: Vec<(char, char)> = Vec::new();
        let (mut first, mut in_range) = (true, false);
        loop {
            match self.next().ok_or("unclosed character class; missing ']'")? {
                ']' if !first => break,
                '-' if !first && !in_range => in_range = true,
                c if in_range => {
                    in_range = false;
                    if let Some(range) = ranges.last_mut() {
                        range.1 = c;
                        if range.1 < range.0 {
                            return Err(format!("invalid range; '{}' > '{}'", range.0, range.1));
                        }
                    }
                }
                c => ranges.push((c, c)),
            }
            first = false;
        }
        if in_range {
            ranges.push(('-', '-'));
        }
        self.push(Part::Class { negated, ranges });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (globset 0.4.14's own answers, taken on Windows and Linux; a difference of 40 million random patterns and paths is none)
    #[test]
    fn globs_match_as_globset_matches_them() {
        let matches = |pattern: &str, path: &str| Glob::new(pattern).unwrap().matches(path.as_bytes());
        for (pattern, yes, no) in [
            ("**/*.spec.luau", &["a.spec.luau", "src/a.spec.luau", "a/b/.spec.luau"][..], &["a.luau", "a.spec.luaux"][..]),
            ("*.luau", &["a.luau", "src/a.luau"], &["a.lua"]),
            ("src/?.luau", &["src/a.luau", "src//.luau"], &["src/ab.luau", "src/é.luau"]),
            ("src/dir", &["src/dir"], &["src/dir/a", "src/dirs", "x/src/dir"]),
            ("src/dir/**", &["src/dir/a", "src/dir/a/b", "src/dir/"], &["src/dir", "src/dirs/a"]),
            ("**/dir/**", &["dir/a", "x/dir/a/b"], &["dir", "x/dir"]),
            ("a/**/b", &["a/b", "a/x/b", "a/x/y/b"], &["ab", "a/xb"]),
            ("**", &["", "a", "a/b"], &[]),
            ("a**b", &["ab", "a/x/b"], &["a/x"]),
            ("**a", &["a", "x/a", "xa"], &["ab"]),
            ("[!a-c]x", &["dx", "/x"], &["ax", "bx"]),
            ("[]a-]x", &["]x", "ax", "-x"], &["bx"]),
            ("[é]", &[], &["é", "e"]),
            ("[é][é]", &["é"], &["e"]),
            ("{a,b}.*", &["a.json", "b."], &["c.json", "a"]),
            ("a{,b}", &["ab"], &["a"]),
            ("a{}b", &["ab"], &["a{}b"]),
            ("a}b,c", &["ab,c"], &["a}b,c"]),
            ("{x/**,**/y}", &["x/a", "y", "q/y"], &["x"]),
            ("***/a", &["xx/a", "/a"], &["a"]),
            ("a/**/**/b", &["a/b", "a/x/b"], &[]),
            ("", &[""], &["a"]),
        ] {
            yes.iter().for_each(|path| assert!(matches(pattern, path), "{pattern} {path}"));
            no.iter().for_each(|path| assert!(!matches(pattern, path), "{pattern} {path}"));
        }
        assert_eq!(matches("src\\*.luau", "src/a.luau"), cfg!(windows));
        assert_eq!(matches("a\\*", "a*"), cfg!(not(windows)));
        let refused = |pattern: &str| Glob::new(pattern).unwrap_err();
        assert_eq!(refused("src/[a"), "unclosed character class; missing ']'");
        assert_eq!(refused("[z-a]"), "invalid range; 'z' > 'a'");
        assert_eq!(refused("{a,b"), "unclosed alternate group; missing '}' (maybe escape '{' with '[{]'?)");
        assert_eq!(refused("{a,{b,c}}"), "nested alternate groups are not allowed");
    }

    /// A rule's paths are spelled as the `$path`s that lead there spell them
    #[test]
    fn rules_follow_the_paths_spelling() {
        let glob = || Arc::new(Glob::new("**").unwrap());
        let prefix = |base: &str, folder: &str| IgnoreRule::spelled(glob(), Path::new(base), Path::new(folder)).map(|rule| rule.prefix);
        assert_eq!(prefix("/p", "/p/src").as_deref(), Some("src/"));
        assert_eq!(prefix("/p", "/p/./src/").as_deref(), Some("src/"));
        assert_eq!(prefix("/p", "/p/src/./lib").as_deref(), Some("src/./lib/"));
        assert_eq!(prefix("/p", "/p/../shared").as_deref(), Some("../shared/"));
        assert_eq!(prefix("/p", "/p/.").as_deref(), Some(""));
        assert_eq!(prefix("/p", "/shared"), None);
        let rule = IgnoreRule { glob: glob(), root: "C:/g/src".into(), prefix: "src/".into() };
        assert_eq!(rule.prefix_of("C:/g/src/a/b").as_deref(), Some("src/a/b/"));
        assert_eq!(rule.prefix_of("C:/g/src").as_deref(), Some("src/"));
        assert_eq!(rule.prefix_of("C:/g/srcs"), None);
        let moved = along(&[rule, IgnoreRule::of_project(glob(), "C:/g/src/pkg")], "C:/g/src/pkg", Path::new("./lib"), "C:/g/src/pkg/lib");
        assert_eq!(moved.iter().map(|rule| rule.prefix.as_str()).collect::<Vec<_>>(), ["src/pkg/./lib/", "lib/"]);
        assert!(moved.iter().all(|rule| rule.root == "C:/g/src/pkg/lib"));
    }

    /// Every compiled fast path, bitset NFA, large NFA and directory-level LeftOut optimization matches the reference
    /// Thompson NFA across patterns, prefixes and entries.
    #[test]
    fn compiled_globs_and_left_out_match_reference_nfa() {
        let ref_match = |pattern: &str, path: &[u8]| -> bool {
            let mut parser = Parser { open: vec![Vec::new()], chars: pattern.chars().peekable(), last: None, before: None };
            parser.parse().unwrap();
            let parts = parser.open.pop().unwrap_or_default();
            let mut steps = Vec::new();
            match parts.as_slice() {
                [Part::Folders] => star(&mut steps),
                parts => emit(parts, &mut steps),
            }
            let mut scratch = MatchScratch::default();
            matches_nfa(&steps, path, &mut scratch)
        };
        let long_pattern = format!("{}?.spec.luau", "a/".repeat(40));
        let patterns: Vec<&str> = vec![
            "",
            "**",
            "*",
            "***",
            "src/dir",
            "src/dir/**",
            "src/dir/*",
            "**/dir/**",
            "**/dir/*",
            "**/README.md",
            "**/sub/README.md",
            "**/*.spec.luau",
            "**/*foo/bar.luau",
            "*.luau",
            "src/*.luau",
            "a**b",
            "**a",
            "**/a**",
            "/**/**",
            "a/**/b",
            "a/**/**/b",
            "src/?.luau",
            "[!a-c]*.luau",
            "{a,b}.*",
            "{x/**,**/y}",
            "**/[a-z]*.{luau,json}",
            &long_pattern,
        ];
        let dirs: &[(&str, &str)] = &[
            ("C:/p", ""),
            ("C:/p/src", "src/"),
            ("C:/p/src/dir", "src/dir/"),
            ("C:/p/src/dir/sub", "src/dir/sub/"),
            ("C:/p/src/dirs", "src/dirs/"),
            ("C:/p/a", "a/"),
            ("C:/p/a/x", "a/x/"),
            ("C:/p/x", "x/"),
            ("C:/p/sub", "sub/"),
            ("C:/other", ""),
        ];
        let entries = [
            "",
            "a",
            "b",
            "x",
            "y",
            "dir",
            "dirs",
            "README.md",
            "a.luau",
            "a.spec.luau",
            ".spec.luau",
            "foo.spec.luau",
            "a.json",
            "dx.luau",
            "é.luau",
        ];
        for &pattern in &patterns {
            let glob = Arc::new(Glob::new(pattern).unwrap());
            let rule = IgnoreRule::of_project(glob.clone(), "C:/p");
            for &(dir, prefix) in dirs {
                let mut left_out = LeftOut::new(std::slice::from_ref(&rule), dir);
                for &entry in &entries {
                    let full = format!("{prefix}{entry}");
                    let expected_glob = ref_match(pattern, full.as_bytes());
                    assert_eq!(glob.matches(full.as_bytes()), expected_glob, "Glob::matches mismatch for pattern={pattern:?} path={full:?}");
                    let expected_dir = dir == "C:/p" || dir.starts_with("C:/p/");
                    let expected_left_out = expected_dir && expected_glob;
                    assert_eq!(left_out.has(entry), expected_left_out, "LeftOut::has mismatch for pattern={pattern:?} dir={dir:?} entry={entry:?} full={full:?}");
                }
            }
        }
        // Verify all three tiers are exercised
        assert!(matches!(Glob::new("**/*.spec.luau").unwrap().compiled, Compiled::Suffix { entry_only: true, .. }));
        assert!(matches!(Glob::new("**/README.md").unwrap().compiled, Compiled::FolderExact { entry_only: true, .. }));
        assert!(matches!(Glob::new("src/dir/**").unwrap().compiled, Compiled::Prefix(_)));
        assert!(matches!(Glob::new("a/**/b").unwrap().compiled, Compiled::Bits { .. }));
        assert!(matches!(Glob::new(&long_pattern).unwrap().compiled, Compiled::Nfa(_)));
        let long_path = format!("{}x.spec.luau", "a/".repeat(40));
        assert!(Glob::new(&long_pattern).unwrap().matches(long_path.as_bytes()));
        assert!(!Glob::new(&long_pattern).unwrap().matches(format!("{}xy.spec.luau", "a/".repeat(40)).as_bytes()));
    }

    /// Multiple Tier-3 NFAs of varying lengths (shorter -> longer, longer -> shorter, up-down transitions) sharing one
    /// `LeftOut` scratch buffer must never carry stale `seen` state between rules or entries.
    #[test]
    fn left_out_reuses_nfa_scratch_across_growing_and_shrinking_patterns() {
        let p64 = format!("src/{}.luau", "?".repeat(64));
        let p70 = format!("src/{}.luau", "?".repeat(70));
        let p66 = format!("src/{}.luau", "?".repeat(66));
        let p80 = format!("src/{}.luau", "?".repeat(80));
        for pattern in [&p64, &p70, &p66, &p80] {
            assert!(matches!(Glob::new(pattern).unwrap().compiled, Compiled::Nfa(_)));
        }
        // Order: 64 -> 70 (grow) -> 66 (shrink) -> 80 (grow again)
        let rules: Vec<IgnoreRule> = [&p64, &p70, &p66, &p80]
            .into_iter()
            .map(|p| IgnoreRule::of_project(Arc::new(Glob::new(p).unwrap()), "C:/p"))
            .collect();
        let mut left_out = LeftOut::new(&rules, "C:/p/src");
        let name = |len: usize| format!("{}.luau", "a".repeat(len));
        // Repeatedly test matching and non-matching lengths across every transition direction
        for _ in 0..3 {
            assert!(left_out.has(&name(70)), "70-char file must match after 64-char NFA");
            assert!(left_out.has(&name(64)), "64-char file must match after 70-char NFA");
            assert!(left_out.has(&name(80)), "80-char file must match after shorter NFAs");
            assert!(left_out.has(&name(66)), "66-char file must match after 80-char NFA");
            assert!(!left_out.has(&name(63)));
            assert!(!left_out.has(&name(65)));
            assert!(!left_out.has(&name(69)));
            assert!(!left_out.has(&name(71)));
            assert!(!left_out.has(&name(79)));
            assert!(!left_out.has(&name(81)));
            assert!(!left_out.has(""));
        }
        // Exact repro sequence: 64 '?' then 70 '?' alone on a sole 70-char file
        let repro_rules = vec![
            IgnoreRule::of_project(Arc::new(Glob::new(&p64).unwrap()), "C:/p"),
            IgnoreRule::of_project(Arc::new(Glob::new(&p70).unwrap()), "C:/p"),
        ];
        let mut repro = LeftOut::new(&repro_rules, "C:/p/src");
        assert!(repro.has(&name(70)), "sole 70-char file must be ignored after 64-char pattern fails");
    }
}

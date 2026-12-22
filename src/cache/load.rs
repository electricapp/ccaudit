// Open the `.db`, or rebuild it from the logs that changed.

use super::build::{self, Input, Tables};
use super::schema::{Header, LineEntry, MAGIC, ModelRate, SessionEntry, UsageRow, VERSION};
use crate::source::{ParsedSession, Rate, Source, SourceFile, prices};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;
use std::fs;
use std::ops::Range;
use std::time::{Duration, SystemTime};

// ── LoadedCache ──

/// One provider's sessions and usage.
pub struct LoadedCache {
    rows: Rows,
    pub models: Vec<String>,
    /// Display names, unique; `project_id`s index these.
    pub projects: Vec<String>,
    prices: u64,
    /// The scan this cache was checked against; `None` when
    /// `CCAUDIT_LAZY` skipped it.
    files: Option<Vec<SourceFile>>,
}

enum Rows {
    /// Slices of the mapped `.db`: nothing is copied.
    Mapped(memmap2::Mmap, Sections),
    /// Built by this run. `models` and `projects` have moved out.
    Built(Tables),
}

/// Byte ranges of the `.db`'s sections, checked against its length.
struct Sections {
    sessions: Range<usize>,
    lines: Range<usize>,
    usage: Range<usize>,
    rates: Range<usize>,
    strings: Range<usize>,
}

/// `range` of the map as records. The ranges come from
/// [`parse_layout`], which checked them.
#[allow(clippy::indexing_slicing)]
fn records<'a, T: bytemuck::Pod>(map: &'a memmap2::Mmap, range: &Range<usize>) -> &'a [T] {
    bytemuck::cast_slice(&map[range.clone()])
}

impl LoadedCache {
    fn built(mut tables: Tables, files: Option<Vec<SourceFile>>) -> Self {
        Self {
            models: std::mem::take(&mut tables.models),
            projects: std::mem::take(&mut tables.projects),
            prices: tables.prices,
            rows: Rows::Built(tables),
            files,
        }
    }

    pub fn sessions(&self) -> &[SessionEntry] {
        match &self.rows {
            Rows::Mapped(map, at) => records(map, &at.sessions),
            Rows::Built(t) => &t.sessions,
        }
    }

    pub fn lines(&self) -> &[LineEntry] {
        match &self.rows {
            Rows::Mapped(map, at) => records(map, &at.lines),
            Rows::Built(t) => &t.lines,
        }
    }

    pub fn usage(&self) -> &[UsageRow] {
        match &self.rows {
            Rows::Mapped(map, at) => records(map, &at.usage),
            Rows::Built(t) => &t.usage,
        }
    }

    /// Each model's rate, by model id.
    pub fn rates(&self) -> &[ModelRate] {
        match &self.rows {
            Rows::Mapped(map, at) => records(map, &at.rates),
            Rows::Built(t) => &t.rates,
        }
    }

    pub const fn prices(&self) -> u64 {
        self.prices
    }

    /// The working directory `s` was run in, or "".
    pub fn cwd(&self, s: &SessionEntry) -> &str {
        let range = s.cwd_start as usize..s.cwd_start as usize + s.cwd_len as usize;
        match &self.rows {
            Rows::Mapped(map, at) => map
                .get(at.strings.clone())
                .and_then(|pool| std::str::from_utf8(pool.get(range)?).ok()),
            Rows::Built(t) => t.strings.get(range),
        }
        .unwrap_or_default()
    }

    /// Usage rows of the session at `index`.
    pub fn usage_of(&self, index: usize) -> &[UsageRow] {
        let rows = self.usage();
        let start = rows.partition_point(|r| (r.session as usize) < index);
        let rest = rows.get(start..).unwrap_or_default();
        let len = rest.partition_point(|r| r.session as usize == index);
        rest.get(..len).unwrap_or_default()
    }

    /// Models with no known price, which therefore bill at $0.
    pub fn unpriced_models(&self) -> impl Iterator<Item = &str> {
        self.models
            .iter()
            .zip(self.rates())
            .filter(|&(_, &r)| matches!(Rate::from(r), Rate::Unpriced))
            .map(|(m, _)| m.as_str())
    }

    /// The logs this cache covers, scanning now if loading it didn't.
    pub fn files(&mut self, source: &dyn Source) -> &[SourceFile] {
        self.files.get_or_insert_with(|| scan(source))
    }
}

// ── Loading ──

/// [`load_all`] for one provider.
pub fn load(source: &dyn Source) -> LoadedCache {
    load_all(&[source])
        .pop()
        .unwrap_or_else(|| LoadedCache::built(Tables::default(), None))
}

/// Load each provider's cache, rebuilding those whose logs or prices
/// changed.
///
/// Models without a price are looked up once for all of them together, so
/// everything returned is priced from the same tables.
pub fn load_all(sources: &[&dyn Source]) -> Vec<LoadedCache> {
    let load = || sources.iter().map(|&s| load_one(s)).collect::<Vec<_>>();
    let caches = load();
    let unpriced: BTreeSet<&str> = caches
        .iter()
        .flat_map(LoadedCache::unpriced_models)
        .collect();
    if prices::fetch_missing(&unpriced) {
        load()
    } else {
        caches
    }
}

fn load_one(source: &dyn Source) -> LoadedCache {
    // For status bars that would rather be one run stale than wait for
    // the scan.
    if std::env::var_os("CCAUDIT_LAZY").is_some() {
        if let Ok(cache) = open(source) {
            return cache;
        }
    }
    let files = scan(source);
    if files.is_empty() {
        return LoadedCache::built(Tables::default(), Some(files));
    }
    let (old, why) = match open(source) {
        Ok(cache) => match stale(&cache, &files) {
            None => {
                return LoadedCache {
                    files: Some(files),
                    ..cache
                };
            }
            Some(why) => (Some(cache), why),
        },
        Err(why) => (None, why),
    };
    rebuild(source, files, old, &why)
}

fn scan(source: &dyn Source) -> Vec<SourceFile> {
    let mut files = source.scan_sources();
    // Overlapping roots list a log twice; its usage counts once.
    if source.log_roots().len() > 1 {
        let mut seen = FxHashSet::default();
        files.retain(|f| seen.insert(f.path_hash));
    }
    files
}

/// Why the `.db` couldn't serve a run as it stood. `CCAUDIT_PROF` prints
/// it, so a slow run says what it was rebuilding for.
enum Stale {
    /// No `.db` to open.
    Missing,
    /// A `.db` of another format, whose header names its version.
    Version(u32),
    /// Not a `.db`, or not all of one.
    Corrupt,
    /// Built from other price tables.
    Prices,
    Logs {
        changed: usize,
        added: usize,
        removed: usize,
    },
}

impl std::fmt::Display for Stale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("no cache file"),
            Self::Version(v) => write!(f, "cache format v{v}, this build reads v{VERSION}"),
            Self::Corrupt => f.write_str("cache file torn or corrupt"),
            Self::Prices => f.write_str("prices changed"),
            Self::Logs {
                changed,
                added,
                removed,
            } => write!(f, "logs: {changed} changed, {added} new, {removed} gone"),
        }
    }
}

fn open(source: &dyn Source) -> Result<LoadedCache, Stale> {
    let file = source
        .cache_path()
        .and_then(|p| fs::File::open(p).ok())
        .ok_or(Stale::Missing)?;
    // SAFETY: a `.db` is only ever replaced by rename, never written in
    // place, so the mapped bytes don't change.
    #[allow(unsafe_code)]
    let map = unsafe { memmap2::Mmap::map(&file) }.map_err(|_| Stale::Corrupt)?;
    let header: Header = map
        .get(..size_of::<Header>())
        .map(bytemuck::pod_read_unaligned)
        .filter(|h: &Header| h.magic == MAGIC)
        .ok_or(Stale::Corrupt)?;
    if header.version != VERSION {
        return Err(Stale::Version(header.version));
    }
    let (at, models, projects) = parse_layout(&header, &map).ok_or(Stale::Corrupt)?;
    Ok(LoadedCache {
        rows: Rows::Mapped(map, at),
        models,
        projects,
        prices: header.prices,
        files: None,
    })
}

/// Reads sections off the front of a `.db`, or `None` past its end.
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn take(&mut self, len: usize) -> Option<Range<usize>> {
        let range = self.pos..self.pos.checked_add(len)?;
        let _ = self.bytes.get(range.clone())?;
        self.pos = range.end;
        Some(range)
    }

    fn records<T>(&mut self, count: u32) -> Option<Range<usize>> {
        self.take((count as usize).checked_mul(size_of::<T>())?)
    }

    /// A u32 length, then that many bytes.
    fn text(&mut self) -> Option<Range<usize>> {
        let len = self.take(4)?;
        let len = u32::from_le_bytes(self.bytes.get(len)?.try_into().ok()?);
        self.take(len as usize)
    }

    fn names(&mut self, count: u32) -> Option<Vec<String>> {
        (0..count)
            .map(|_| {
                let name = self.text()?;
                Some(std::str::from_utf8(self.bytes.get(name)?).ok()?.to_owned())
            })
            .collect()
    }
}

fn parse_layout(h: &Header, bytes: &[u8]) -> Option<(Sections, Vec<String>, Vec<String>)> {
    let mut r = Reader {
        bytes,
        pos: size_of::<Header>(),
    };
    let sessions = r.records::<SessionEntry>(h.num_sessions)?;
    let lines = r.records::<LineEntry>(h.num_lines)?;
    let usage = r.records::<UsageRow>(h.num_usage)?;
    let rates = r.records::<ModelRate>(h.num_models)?;
    let models = r.names(h.num_models)?;
    let projects = r.names(h.num_projects)?;
    let strings = r.text()?;
    let sections = Sections {
        sessions,
        lines,
        usage,
        rates,
        strings,
    };
    // Exact: the file isn't fsynced, and any other length is a torn one.
    (r.pos == bytes.len()).then_some((sections, models, projects))
}

/// How `cache` falls short of the current prices and `files`, if it does.
fn stale(cache: &LoadedCache, files: &[SourceFile]) -> Option<Stale> {
    if cache.prices() != prices::fingerprint() {
        return Some(Stale::Prices);
    }
    let by_hash: FxHashMap<u64, &SourceFile> = files.iter().map(|f| (f.path_hash, f)).collect();
    let (mut found, mut changed) = (0, 0);
    for s in cache.sessions() {
        if let Some(f) = by_hash.get(&s.path_hash) {
            found += 1;
            changed += usize::from(!is_unchanged(s, f));
        }
    }
    let added = files.len() - found;
    let removed = cache.sessions().len() - found;
    (changed + added + removed > 0).then_some(Stale::Logs {
        changed,
        added,
        removed,
    })
}

const fn is_unchanged(s: &SessionEntry, f: &SourceFile) -> bool {
    s.mtime == f.mtime && s.size == f.size
}

// ── Rebuilding ──

/// How a changed log was brought into the rebuilt cache.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reparse {
    /// Only the bytes after its old resume point were parsed.
    Appended,
    /// Parsed whole, because…
    New,
    NoResume,
    Shrank,
    Rewritten,
}

impl Reparse {
    const fn label(self) -> &'static str {
        match self {
            Self::Appended => "appended",
            Self::New => "new",
            Self::NoResume => "no resume point",
            Self::Shrank => "shrank",
            Self::Rewritten => "rewritten",
        }
    }
}

/// A log to parse, with its row in the old cache if it has one.
struct Changed {
    file: SourceFile,
    old_row: Option<usize>,
}

/// Bring the cache up to date with `files`: unchanged sessions are copied
/// from `old`, grown ones parse only what was appended, and the rest are
/// parsed whole.
fn rebuild(
    source: &dyn Source,
    files: Vec<SourceFile>,
    old: Option<LoadedCache>,
    why: &Stale,
) -> LoadedCache {
    let fingerprint = prices::fingerprint();
    let old_rows: FxHashMap<u64, (usize, &SessionEntry)> = old
        .iter()
        .flat_map(|c| c.sessions().iter().enumerate())
        .map(|(row, s)| (s.path_hash, (row, s)))
        .collect();

    let mut inputs: Vec<Input> = Vec::with_capacity(files.len());
    let mut changed: Vec<Changed> = Vec::new();
    for file in &files {
        let file = file.clone();
        match old_rows.get(&file.path_hash) {
            Some(&(row, s)) if is_unchanged(s, &file) => inputs.push(Input {
                file,
                kept: Some(row),
                parsed: None,
            }),
            found => changed.push(Changed {
                file,
                old_row: found.map(|&(row, _)| row),
            }),
        }
    }
    let reused = inputs.len();

    let resume_of = |c: &Changed| old.as_ref()?.sessions().get(c.old_row?)?.resume();
    let (whole, whole_bytes) = changed
        .iter()
        .filter(|c| resume_of(c).is_none_or(|r| c.file.size < r.offset))
        .fold((0, 0), |(n, bytes), c| (n + 1, bytes + c.file.size));
    super::notice::announce_indexing(whole, whole_bytes);

    let parse = |c: &Changed| -> (Option<ParsedSession>, Reparse) {
        let why = match (c.old_row, resume_of(c)) {
            (None, _) => Reparse::New,
            (Some(_), None) => Reparse::NoResume,
            (Some(_), Some(r)) if c.file.size < r.offset => Reparse::Shrank,
            (Some(_), Some(r)) => {
                let gained = source.parse_appended(&c.file, r);
                if gained.is_some() {
                    return (gained, Reparse::Appended);
                }
                Reparse::Rewritten
            }
        };
        (source.parse_session(&c.file), why)
    };
    // A live session changes one to three logs; waking rayon's pool costs
    // more than parsing them.
    const PAR_MIN: usize = 8;
    let results: Vec<(Option<ParsedSession>, Reparse)> = if changed.len() >= PAR_MIN {
        changed.par_iter().map(parse).collect()
    } else {
        changed.iter().map(parse).collect()
    };
    if std::env::var_os("CCAUDIT_PROF").is_some() {
        report_rebuild(why, reused, &changed, &results);
    }
    let save = should_save(why, &changed, &results, old.as_ref());

    inputs.extend(
        changed
            .into_iter()
            .zip(results)
            .filter_map(|(c, (p, how))| {
                Some(Input {
                    file: c.file,
                    kept: c.old_row.filter(|_| how == Reparse::Appended),
                    parsed: Some(p?),
                })
            }),
    );
    let tables = build::build(inputs, old.as_ref(), source, fingerprint);
    // Unmap the old `.db` first: Windows won't rename over a mapped file.
    drop(old);
    if save {
        if let Some(path) = source.cache_path() {
            let _ = build::write_cache(&tables, &path);
        }
    }
    LoadedCache::built(tables, Some(files))
}

/// Whether to write the rebuilt cache out.
///
/// A live session appends a few lines between two polls of a status bar,
/// and the `.db` holds the whole history: megabytes written per poll to
/// save parsing a few KB. While the only change is a small, recent
/// append, the old file is as good a starting point for the next run, so
/// it stays until the session goes quiet or has grown enough.
fn should_save(
    why: &Stale,
    changed: &[Changed],
    results: &[(Option<ParsedSession>, Reparse)],
    old: Option<&LoadedCache>,
) -> bool {
    const MAX_UNSAVED: u64 = 256 << 10;
    const QUIET: Duration = Duration::from_mins(1);
    let only_grew = matches!(
        why,
        Stale::Logs {
            added: 0,
            removed: 0,
            ..
        }
    ) && results.iter().all(|&(_, how)| how == Reparse::Appended);
    if !only_grew {
        return true;
    }
    let old_size = |c: &Changed| Some(old?.sessions().get(c.old_row?)?.size);
    let unsaved: u64 = changed
        .iter()
        .map(|c| c.file.size.saturating_sub(old_size(c).unwrap_or(0)))
        .sum();
    let live = changed.iter().any(|c| {
        SystemTime::UNIX_EPOCH
            .checked_add(Duration::from_secs(c.file.mtime))
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age < QUIET)
    });
    unsaved > MAX_UNSAVED || !live
}

/// The `CCAUDIT_PROF` account of a rebuild: why it ran, what each changed
/// log cost, and the largest logs it parsed whole, with the reason.
#[allow(clippy::print_stderr)]
fn report_rebuild(
    why: &Stale,
    reused: usize,
    changed: &[Changed],
    results: &[(Option<ParsedSession>, Reparse)],
) {
    let mut whole: Vec<(&SourceFile, Reparse)> = changed
        .iter()
        .zip(results)
        .map(|(c, &(_, how))| (&c.file, how))
        .filter(|&(_, how)| how != Reparse::Appended)
        .collect();
    let whole_bytes: u64 = whole.iter().map(|(f, _)| f.size).sum();
    eprintln!(
        "db: rebuild ({why}): {reused} reused, {} appended, {} parsed whole ({} MB)",
        changed.len() - whole.len(),
        whole.len(),
        whole_bytes >> 20
    );
    whole.sort_by_key(|(f, _)| std::cmp::Reverse(f.size));
    for (f, how) in whole.iter().take(5) {
        eprintln!(
            "db:   {} MB, {}: {}",
            f.size >> 20,
            how.label(),
            f.path.display()
        );
    }
}

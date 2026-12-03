// mmap + load + incremental rebuild.
//
// Two storage modes: Mmap (zero-copy hot path) and Owned (cold rebuild
// returns owned Vecs). Callers see the same `LoadedCache::sessions()`
// etc. either way.

use super::build::{self, BuiltCache};
use super::schema::{
    HDR_SZ, Header, LINE_HAS_ID, LINE_SZ, LineEntry, MAGIC, ModelRate, PREAGG_SZ, PreAgg, RATE_SZ,
    SESS_EXT_SZ, SESS_SZ, SessionEntry, SessionExt, VERSION,
};
use crate::source::{ModelRates, ParsedLine, ParsedSession, ResolvedRate, Source, SourceFile};
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::fs;

// ── LoadedCache ──

pub enum CacheStorage {
    // Zero-copy hot/lazy path: slices point directly into the mmap.
    Mmap {
        mmap: memmap2::Mmap,
        sess: (usize, usize),
        sess_ext: (usize, usize),
        lines: (usize, usize),
        ts: (usize, usize),
        preaggs: (usize, usize),
        rates: (usize, usize),
        strings: (usize, usize), // raw strings pool, sliced lazily
    },
    // Cold rebuild or `empty()`: owned Vecs.
    Owned {
        sessions: Vec<SessionEntry>,
        sessions_ext: Vec<SessionExt>,
        lines: Vec<LineEntry>,
        ts_unix: Vec<i64>,
        preaggs: Vec<PreAgg>,
        rates: Vec<ModelRate>,
        strings: Vec<u8>,
    },
}

pub struct LoadedCache {
    storage: CacheStorage,
    pub models: Vec<String>,
    pub projects: Vec<String>,
}

// All slice ranges below are validated against the mmap length at load
// time (see `cold_load`); `clippy::indexing_slicing` would be noise.
#[allow(clippy::indexing_slicing)]
impl LoadedCache {
    pub fn sessions(&self) -> &[SessionEntry] {
        match &self.storage {
            CacheStorage::Mmap { mmap, sess, .. } => bytemuck::cast_slice(&mmap[sess.0..sess.1]),
            CacheStorage::Owned { sessions, .. } => sessions,
        }
    }
    pub fn sessions_ext(&self) -> &[SessionExt] {
        match &self.storage {
            CacheStorage::Mmap { mmap, sess_ext, .. } => {
                bytemuck::cast_slice(&mmap[sess_ext.0..sess_ext.1])
            }
            CacheStorage::Owned { sessions_ext, .. } => sessions_ext,
        }
    }
    pub fn lines(&self) -> &[LineEntry] {
        match &self.storage {
            CacheStorage::Mmap { mmap, lines, .. } => bytemuck::cast_slice(&mmap[lines.0..lines.1]),
            CacheStorage::Owned { lines, .. } => lines,
        }
    }
    pub fn ts_unix(&self) -> &[i64] {
        match &self.storage {
            CacheStorage::Mmap { mmap, ts, .. } => bytemuck::cast_slice(&mmap[ts.0..ts.1]),
            CacheStorage::Owned { ts_unix, .. } => ts_unix,
        }
    }
    pub fn preaggs(&self) -> &[PreAgg] {
        match &self.storage {
            CacheStorage::Mmap { mmap, preaggs, .. } => {
                bytemuck::cast_slice(&mmap[preaggs.0..preaggs.1])
            }
            CacheStorage::Owned { preaggs, .. } => preaggs,
        }
    }
    fn stored_rates(&self) -> &[ModelRate] {
        match &self.storage {
            CacheStorage::Mmap { mmap, rates, .. } => bytemuck::cast_slice(&mmap[rates.0..rates.1]),
            CacheStorage::Owned { rates, .. } => rates,
        }
    }

    /// Per-model rates for pricing this cache's rows: the ones it was
    /// built with, so no price table (or `prices.json`) is consulted.
    /// Falls back to resolving through `source` for a cache that carries
    /// none (the cross-source union's name-only cache).
    pub fn model_rates<S: Source + ?Sized>(&self, source: &S) -> ModelRates {
        build::rates_from_stored(&self.models, self.stored_rates())
            .unwrap_or_else(|| ModelRates::build(source, &self.models))
    }
    fn strings(&self) -> &[u8] {
        match &self.storage {
            CacheStorage::Mmap { mmap, strings, .. } => &mmap[strings.0..strings.1],
            CacheStorage::Owned { strings, .. } => strings,
        }
    }

    /// Display name for session `idx` — UTF-8 bytes from the strings
    /// pool, decoded on demand. Cold path; only the `session` report
    /// hits this.
    pub fn display_name(&self, idx: usize) -> &str {
        let Some(ext) = self.sessions_ext().get(idx) else {
            return "";
        };
        let off = ext.display_name_off as usize;
        let len = ext.display_name_len as usize;
        self.strings()
            .get(off..off + len)
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("")
    }

    /// Short session id derived from the JSONL filename.
    pub fn session_id(&self, idx: usize) -> &str {
        let Some(ext) = self.sessions_ext().get(idx) else {
            return "";
        };
        let off = ext.session_id_off as usize;
        let len = ext.session_id_len as usize;
        self.strings()
            .get(off..off + len)
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("")
    }
}

// ── Public entry point ──

/// Load (or cold-rebuild) the per-source cache. Mmaps the existing
/// `.db` if every source file's `(mtime, size)` still matches; rebuilds
/// (parsing only the changed files) otherwise.
pub fn load<S: Source + ?Sized>(source: &S) -> LoadedCache {
    let cache = load_once(source);
    if crate::source::prices::refresh_unpriced_if_needed() {
        load_once(source)
    } else {
        cache
    }
}

fn load_once<S: Source + ?Sized>(source: &S) -> LoadedCache {
    // Lazy mode: skip the filesystem scan and use the cache as-is. Opt-in
    // via CCAUDIT_LAZY=1 for status-bar integrations where one-run
    // staleness is OK in exchange for ~0ms startup.
    if std::env::var_os("CCAUDIT_LAZY").is_some() {
        if let Some(mmap) = try_load_mmap(source) {
            if let Some(c) = cache_from_mmap(mmap) {
                return c;
            }
        }
    }

    let sources = source.scan_sources();
    if sources.is_empty() {
        return empty();
    }
    match try_hot_path(source, &sources) {
        Ok(c) => c,
        Err(why) => cold_rebuild(source, sources, &why),
    }
}

/// Why the `.db` couldn't serve a run as it stood. `CCAUDIT_PROF` prints
/// it, so a slow run says what it was rebuilding for.
enum Stale {
    /// No `.db` to open.
    Missing,
    /// A `.db` this build can't read: `version` is the format it claims,
    /// when its header names one.
    Unreadable { version: Option<u32> },
    /// `prices.json` is newer than the `.db`, whose costs may predate it.
    PricesNewer,
    /// The scanned logs differ from the ones the `.db` was built from.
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
            Self::Unreadable { version: Some(v) } if *v != VERSION => {
                write!(f, "cache format v{v}, this build reads v{VERSION}")
            }
            Self::Unreadable { .. } => f.write_str("cache file torn or corrupt"),
            Self::PricesNewer => f.write_str("prices.json is newer than the cache"),
            Self::Logs {
                changed,
                added,
                removed,
            } => write!(f, "logs: {changed} changed, {added} new, {removed} gone"),
        }
    }
}

// ── mmap ──

fn try_load_mmap<S: Source + ?Sized>(source: &S) -> Option<memmap2::Mmap> {
    let path = source.cache_path()?;
    let file = fs::File::open(&path).ok()?;
    #[allow(unsafe_code)]
    let mmap = unsafe { memmap2::Mmap::map(&file).ok()? };
    Some(mmap)
}

/// Whether `prices.json` is newer than the `.db`, so the rates (and the
/// `PreAgg` costs) it was built with may be out of date.
///
/// `PreAgg` costs are frozen at build time, so a prices.json newer than
/// the .db (dropped in manually — a path the refresh-prices error text
/// recommends) must invalidate the cache even though every JSONL
/// fingerprint still matches. `refresh-prices` itself deletes the .db,
/// but a hand-copied file doesn't.
fn prices_newer_than_db<S: Source + ?Sized>(source: &S) -> bool {
    let mtime = |p: Option<std::path::PathBuf>| fs::metadata(p?).ok()?.modified().ok();
    match (
        mtime(source.cache_path()),
        mtime(crate::source::prices::cache_path()),
    ) {
        (Some(db), Some(prices)) => prices > db,
        _ => false,
    }
}

fn try_hot_path<S: Source + ?Sized>(
    source: &S,
    sources: &[SourceFile],
) -> Result<LoadedCache, Stale> {
    if prices_newer_than_db(source) {
        return Err(Stale::PricesNewer);
    }
    let mmap = try_load_mmap(source).ok_or(Stale::Missing)?;
    let version = db_version(&mmap);
    let cache = cache_from_mmap(mmap).ok_or(Stale::Unreadable { version })?;
    match log_diff(cache.sessions(), sources) {
        Some(stale) => Err(stale),
        None => Ok(cache),
    }
}

/// The format version a `.db`'s header claims, when it has ours.
fn db_version(bytes: &[u8]) -> Option<u32> {
    let header: &Header = bytemuck::try_from_bytes(bytes.get(..HDR_SZ)?).ok()?;
    (header.magic == MAGIC).then_some(header.version)
}

/// How the scanned logs differ from the ones the `.db` holds; `None`
/// when they match exactly.
fn log_diff(sessions: &[SessionEntry], sources: &[SourceFile]) -> Option<Stale> {
    // Sessions on disk are stored in `started_at` order rather than
    // path_hash order, so we can't zip-compare. Build a hash-map of
    // sources keyed by path_hash and look up each session.
    let src_by_hash: FxHashMap<u64, &SourceFile> =
        sources.iter().map(|s| (s.path_hash, s)).collect();
    let mut found = 0;
    let mut changed = 0;
    for entry in sessions {
        if let Some(src) = src_by_hash.get(&entry.path_hash) {
            found += 1;
            if entry.mtime != src.mtime || entry.size != src.size {
                changed += 1;
            }
        }
    }
    let removed = sessions.len() - found;
    let added = sources.len().saturating_sub(found);
    (changed + added + removed > 0).then_some(Stale::Logs {
        changed,
        added,
        removed,
    })
}

/// A cache carrying only the interned name tables.
///
/// The cross-source union renders from a merged rollup rather than from
/// rows: renderers reach into the cache only for `models` / `projects`
/// names and session labels, all of which are names. Handing them one of
/// these keeps the union off the row-shaped paths entirely, so there is
/// no need to splice several providers' sessions, lines and preaggs into
/// one address space just to print a table.
pub fn names_only(models: Vec<String>, projects: Vec<String>) -> LoadedCache {
    LoadedCache {
        models,
        projects,
        ..empty()
    }
}

const fn empty() -> LoadedCache {
    LoadedCache {
        storage: CacheStorage::Owned {
            sessions: Vec::new(),
            sessions_ext: Vec::new(),
            lines: Vec::new(),
            ts_unix: Vec::new(),
            preaggs: Vec::new(),
            rates: Vec::new(),
            strings: Vec::new(),
        },
        models: Vec::new(),
        projects: Vec::new(),
    }
}

// ── Parse + construct ──

struct CacheLayout {
    sess_range: (usize, usize),
    sess_ext_range: (usize, usize),
    lines_range: (usize, usize),
    ts_range: (usize, usize),
    preagg_range: (usize, usize),
    rates_range: (usize, usize),
    strings_range: (usize, usize),
    models: Vec<String>,
    projects: Vec<String>,
}

// Length is checked up-front against every section offset, so the
// subsequent slices are proven safe.
#[allow(clippy::indexing_slicing)]
fn parse_cache_layout(bytes: &[u8]) -> Option<CacheLayout> {
    if bytes.len() < HDR_SZ {
        return None;
    }
    let header: Header = *bytemuck::from_bytes(&bytes[..HDR_SZ]);
    if header.magic != MAGIC || header.version != VERSION {
        return None;
    }

    let n_sess = header.num_sessions as usize;
    let n_lines = header.num_lines as usize;
    let n_preaggs = header.num_preaggs as usize;
    let n_models = header.num_models as usize;

    let sess_end = HDR_SZ + n_sess * SESS_SZ;
    let sess_ext_end = sess_end + n_sess * SESS_EXT_SZ;
    let lines_end = sess_ext_end + n_lines * LINE_SZ;
    let ts_end = lines_end + n_lines * 8;
    let preagg_end = ts_end + n_preaggs * PREAGG_SZ;
    let rates_end = preagg_end + (n_models + 1) * RATE_SZ;
    if bytes.len() < rates_end {
        return None;
    }

    let (models, after_models) = read_string_vec(bytes, rates_end)?;
    if models.len() != n_models {
        return None;
    }
    let (projects, after_projects) = read_string_vec(bytes, after_models)?;
    if after_projects + 4 > bytes.len() {
        return None;
    }
    let slen = u32::from_le_bytes(
        bytes
            .get(after_projects..after_projects + 4)?
            .try_into()
            .ok()?,
    ) as usize;
    let strings_start = after_projects + 4;
    let strings_end = strings_start + slen;
    // Exact, not `<`: the strings pool is the last section, so any other
    // length is a torn or foreign file (the writer doesn't fsync).
    if bytes.len() != strings_end {
        return None;
    }

    Some(CacheLayout {
        sess_range: (HDR_SZ, sess_end),
        sess_ext_range: (sess_end, sess_ext_end),
        lines_range: (sess_ext_end, lines_end),
        ts_range: (lines_end, ts_end),
        preagg_range: (ts_end, preagg_end),
        rates_range: (preagg_end, rates_end),
        strings_range: (strings_start, strings_end),
        models,
        projects,
    })
}

fn cache_from_mmap(mmap: memmap2::Mmap) -> Option<LoadedCache> {
    let p = parse_cache_layout(&mmap[..])?;
    Some(LoadedCache {
        storage: CacheStorage::Mmap {
            mmap,
            sess: p.sess_range,
            sess_ext: p.sess_ext_range,
            lines: p.lines_range,
            ts: p.ts_range,
            preaggs: p.preagg_range,
            rates: p.rates_range,
            strings: p.strings_range,
        },
        models: p.models,
        projects: p.projects,
    })
}

// ── Cold rebuild with incremental reparse ──

// When a live session appends a few lines, only one JSONL's (mtime,
// size) changes. We load the old cache (structurally, without full
// validation), keep every session whose fingerprint still matches, and
// reparse only the ones that actually differ — and of those, only the
// appended bytes when the old entry carries a resume point.
fn cold_rebuild<S: Source + ?Sized>(
    source: &S,
    sources: Vec<SourceFile>,
    why: &Stale,
) -> LoadedCache {
    // Read in place: only the reused rows are copied (into the parsed
    // sessions `build` takes), and the map is dropped before
    // `finalize` renames the new `.db` over it.
    let existing: Option<LoadedCache> = try_load_mmap(source).and_then(cache_from_mmap);

    let old_by_hash: FxHashMap<u64, usize> = existing
        .as_ref()
        .map(|c| {
            c.sessions()
                .iter()
                .enumerate()
                .map(|(i, s)| (s.path_hash, i))
                .collect()
        })
        .unwrap_or_default();

    // Changed files carry their old index, if any, for the append path.
    let mut to_parse: Vec<(SourceFile, Option<usize>)> = Vec::new();
    let mut reusable: Vec<(SourceFile, usize)> = Vec::new();
    for src in sources {
        let old = old_by_hash
            .get(&src.path_hash)
            .copied()
            .and_then(|i| Some((i, existing.as_ref()?.sessions().get(i)?)));
        match old {
            Some((i, s)) if s.mtime == src.mtime && s.size == src.size => {
                reusable.push((src, i));
            }
            Some((i, _)) => to_parse.push((src, Some(i))),
            None => to_parse.push((src, None)),
        }
    }

    let old_resume = |old_idx: Option<usize>| {
        let old = existing.as_ref()?;
        old.sessions_ext().get(old_idx?)?.resume()
    };
    // A log whose old row can't resume is read whole: announce it when
    // those reads add up to a wait.
    let (whole, whole_bytes) = to_parse
        .iter()
        .filter(|(src, old_idx)| old_resume(*old_idx).is_none_or(|r| src.size < r.offset))
        .fold((0, 0), |(n, bytes), (src, _)| (n + 1, bytes + src.size));
    super::notice::announce_indexing(whole, whole_bytes);

    let parse = |(src, old_idx): &(SourceFile, Option<usize>)| -> (Option<ParsedSession>, Reparse) {
        let why = match (*old_idx, old_resume(*old_idx)) {
            (None, _) => Reparse::New,
            (Some(_), None) => Reparse::NoResume,
            (Some(_), Some(resume)) if src.size < resume.offset => Reparse::Shrank,
            (Some(i), Some(_)) => {
                let appended = existing
                    .as_ref()
                    .and_then(|old| reconstruct_from_cache(old, i, src))
                    .and_then(|prev| source.parse_appended(src, prev));
                if appended.is_some() {
                    return (appended, Reparse::Appended);
                }
                Reparse::Rewritten
            }
        };
        (source.parse_session(src), why)
    };

    // Skip rayon for small batches: spawning + thread-pool overhead
    // dominates on a handful of sessions (typical "warm" reparse touches
    // 1–3 changed files). Threshold picked to amortize spinup roughly.
    const PAR_THRESHOLD: usize = 8;
    let results: Vec<(Option<ParsedSession>, Reparse)> = if to_parse.len() >= PAR_THRESHOLD {
        to_parse.par_iter().map(parse).collect()
    } else {
        to_parse.iter().map(parse).collect()
    };
    if std::env::var_os("CCAUDIT_PROF").is_some() {
        report_rebuild(why, reusable.len(), &to_parse, &results);
    }

    let mut inputs: Vec<build::Input> = results
        .into_iter()
        .filter_map(|(p, _)| p.map(build::Input::Parsed))
        .collect();
    let mut prior_rates: FxHashMap<String, ResolvedRate> = FxHashMap::default();
    if let Some(old) = existing.as_ref() {
        inputs.extend(reusable.iter().map(|(src, idx)| build::Input::Kept {
            idx: *idx,
            path_hash: src.path_hash,
            mtime: src.mtime,
            size: src.size,
        }));
        // The old rates hold unless prices.json changed since they were
        // resolved; any other rate change is a different file or VERSION.
        if !prices_newer_than_db(source) {
            if let Some((rates, _)) = build::resolved_from_stored(&old.models, old.stored_rates()) {
                prior_rates = old.models.iter().cloned().zip(rates).collect();
            }
        }
    }

    let built = build::build(inputs, existing.as_ref(), source, &prior_rates);
    // The new `.db` replaces the one `existing` maps: unmap it first, as
    // Windows won't rename over a mapped file.
    drop(existing);
    finalize(built, source)
}

/// How a changed log was brought into the rebuilt `.db`.
#[derive(Clone, Copy)]
enum Reparse {
    /// Only the bytes after its old resume point were parsed.
    Appended,
    /// Parsed whole: the `.db` had no row for it.
    New,
    /// Parsed whole: its old row ended mid-line, so it couldn't resume.
    NoResume,
    /// Parsed whole: the log is now shorter than the old parse read.
    Shrank,
    /// Parsed whole: the bytes before the resume point changed.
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

/// The `CCAUDIT_PROF` account of a rebuild: why it ran, what each changed
/// log cost, and the largest logs it parsed whole, with the reason.
#[allow(clippy::print_stderr)]
fn report_rebuild(
    why: &Stale,
    reused: usize,
    to_parse: &[(SourceFile, Option<usize>)],
    results: &[(Option<ParsedSession>, Reparse)],
) {
    let mut appended = 0;
    let mut whole: Vec<(&SourceFile, Reparse)> = Vec::new();
    for ((src, _), (_, how)) in to_parse.iter().zip(results) {
        match how {
            Reparse::Appended => appended += 1,
            _ => whole.push((src, *how)),
        }
    }
    let whole_bytes: u64 = whole.iter().map(|(src, _)| src.size).sum();
    eprintln!(
        "db: rebuild ({why}): {reused} reused, {appended} appended, {} parsed whole ({} MB)",
        whole.len(),
        whole_bytes >> 20
    );
    whole.sort_by_key(|(src, _)| std::cmp::Reverse(src.size));
    for (src, how) in whole.iter().take(5) {
        eprintln!(
            "db:   {} MB, {}: {}",
            src.size >> 20,
            how.label(),
            src.path.display()
        );
    }
}

fn finalize<S: Source + ?Sized>(built: BuiltCache, source: &S) -> LoadedCache {
    if let Some(path) = source.cache_path() {
        let _ = build::write_cache(&built, &path);
    }
    LoadedCache {
        storage: CacheStorage::Owned {
            sessions: built.sessions,
            sessions_ext: built.sessions_ext,
            lines: built.lines,
            ts_unix: built.ts_unix,
            preaggs: built.preaggs,
            rates: built.rates,
            strings: built.strings,
        },
        models: built.models,
        projects: built.projects,
    }
}

// Rehydrate a ParsedSession straight from the existing cache so we can
// feed it back into build() next to freshly-parsed ones. build() rebuilds
// intern tables from scratch, so handing it plain Strings is fine.
fn reconstruct_from_cache(
    cache: &LoadedCache,
    old_idx: usize,
    src: &SourceFile,
) -> Option<ParsedSession> {
    let s = cache.sessions().get(old_idx)?;
    let start = s.line_start as usize;
    let end = start + s.line_count as usize;
    let lines_slice = cache.lines().get(start..end)?;
    let ts_slice = cache.ts_unix().get(start..end)?;
    let mut lines = Vec::with_capacity(lines_slice.len());
    for l in lines_slice {
        let model = if l.model_id == u16::MAX {
            None
        } else {
            cache.models.get(l.model_id as usize).cloned()
        };
        let msg_id_hash = if l.flags & LINE_HAS_ID != 0 {
            Some(l.msg_id_hash)
        } else {
            None
        };
        lines.push(ParsedLine {
            day: l.day,
            msg_id_hash,
            model,
            input: l.input,
            output: l.output,
            cache_read: l.cache_read,
            cache_create: l.cache_create,
            cache_create_1h: l.cache_create_1h,
        });
    }
    let started_at = if s.started_ts == i64::MIN {
        None
    } else {
        DateTime::<Utc>::from_timestamp(s.started_ts, 0)
    };
    let session_model = if s.session_model_id == u16::MAX {
        None
    } else {
        cache.models.get(s.session_model_id as usize).cloned()
    };
    Some(ParsedSession {
        path_hash: src.path_hash,
        mtime: src.mtime,
        size: src.size,
        started_at,
        session_model,
        display_name: cache.display_name(old_idx).to_string(),
        session_id: cache.session_id(old_idx).to_string(),
        project_name: if s.project_id == u16::MAX {
            None
        } else {
            cache.projects.get(s.project_id as usize).cloned()
        },
        lines,
        ts_unix: ts_slice.to_vec(),
        resume: cache
            .sessions_ext()
            .get(old_idx)
            .and_then(SessionExt::resume),
    })
}

fn read_string_vec(bytes: &[u8], mut pos: usize) -> Option<(Vec<String>, usize)> {
    if pos + 4 > bytes.len() {
        return None;
    }
    let count = u32::from_le_bytes(bytes.get(pos..pos + 4)?.try_into().ok()?) as usize;
    pos += 4;
    // Cap the pre-allocation by what the remaining bytes could possibly
    // hold (each entry needs ≥2 bytes for its length prefix): a corrupt
    // count must fail the per-entry bounds checks below, not abort the
    // process with a multi-GB allocation request.
    let mut out = Vec::with_capacity(count.min(bytes.len().saturating_sub(pos) / 2));
    for _ in 0..count {
        if pos + 2 > bytes.len() {
            return None;
        }
        let len = u16::from_le_bytes(bytes.get(pos..pos + 2)?.try_into().ok()?) as usize;
        pos += 2;
        if pos + len > bytes.len() {
            return None;
        }
        let s = std::str::from_utf8(bytes.get(pos..pos + len)?)
            .ok()?
            .to_string();
        pos += len;
        out.push(s);
    }
    Some((out, pos))
}

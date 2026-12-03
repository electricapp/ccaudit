// Source: per-provider log schema + pricing.
//
// Every upstream (Claude Code, Codex, Pi, OpenCode, Amp, …) writes JSONL
// in its own shape with its own model names and its own pricing. The
// `Source` trait hides all of that from the cache + aggregation + report
// layers so they stay provider-agnostic.

use chrono::{DateTime, NaiveDate, Utc};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub mod claude_code;
pub mod codex;
pub mod price_table;
pub mod prices;

#[cfg(target_os = "macos")]
pub mod bulk_scan_darwin;
#[cfg(unix)]
mod scan_unix;

// ── Canonical records ──
// These are what every layer above `source` sees. Providers produce
// them; cache/agg/report consume them.

pub struct ParsedSession {
    pub path_hash: u64,
    pub mtime: u64,
    pub size: u64,
    pub started_at: Option<DateTime<Utc>>,
    pub session_model: Option<String>,
    pub display_name: String,
    pub session_id: String,
    /// Some("foo/bar") when the provider groups sessions by project
    /// (Claude Code derives this from the logs directory name); None
    /// for providers that don't have a project concept (Codex stores
    /// everything under a flat `~/.codex/sessions/`).
    pub project_name: Option<String>,
    pub lines: Vec<ParsedLine>,
    pub ts_unix: Vec<i64>,
    /// Where [`Source::parse_appended`] can pick this session back up
    /// once its log grows. `None` when the provider can't resume it, or
    /// the parse ended on a line that may still be mid-write.
    pub resume: Option<Resume>,
}

/// A point in an append-only log up to which a [`ParsedSession`] already
/// accounts for every byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resume {
    /// Byte offset just past the last line consumed.
    pub offset: u64,
    /// `fnv1a` of the [`RESUME_WINDOW`] bytes ending at `offset`. A
    /// mismatch means the file was rewritten, not appended to.
    pub tail_hash: u64,
    /// Provider-defined parse state the appended lines are merged
    /// against (Claude Code: which first-wins fields are already set).
    pub flags: u32,
}

/// Bytes before a resume offset that must be unchanged for an append.
pub const RESUME_WINDOW: usize = 4096;

impl Resume {
    /// The resume point after `data[..offset]`, which is the start of
    /// the file the parse read.
    pub fn at(data: &[u8], offset: usize, flags: u32) -> Option<Self> {
        Some(Self {
            offset: offset as u64,
            tail_hash: resume_window_hash(data, offset)?,
            flags,
        })
    }
}

/// `fnv1a` of the [`RESUME_WINDOW`] bytes ending at `offset` (fewer when
/// the file is shorter). `None` when `offset` is past the end of `data`.
pub fn resume_window_hash(data: &[u8], offset: usize) -> Option<u64> {
    data.get(offset.saturating_sub(RESUME_WINDOW)..offset)
        .map(fnv1a)
}

pub struct ParsedLine {
    pub day: i32,
    pub msg_id_hash: Option<u64>,
    pub model: Option<String>,
    pub input: u32,
    pub output: u32,
    pub cache_read: u32,
    /// Total cache-creation tokens, both TTLs.
    pub cache_create: u32,
    /// Portion of `cache_create` written at the 1-hour TTL. A subset of
    /// it, priced at a higher rate — see [`Tokens`].
    pub cache_create_1h: u32,
    // NOTE: when a provider (o1/o3-style reasoning models) starts emitting
    // reasoning-class tokens, add `pub reasoning: u32` here, mirror it in
    // Pricing + compute_cost, add a matching column to LineEntry / PreAgg
    // in `cache/schema.rs` (re-checking the size_of asserts), and bump
    // `VERSION`. Today every shipping provider maps cleanly into the four
    // columns above so the slot would just waste bytes.
}

#[derive(Clone)]
pub struct SourceFile {
    pub path: PathBuf,
    pub path_hash: u64,
    pub mtime: u64,
    pub size: u64,
}

/// Token counts for one pricing call.
///
/// `cache_write_1h` is the portion of `cache_write` written at the
/// 1-hour TTL — a subset of it, not an amount on top. Anthropic bills
/// the two cache TTLs at different multiples of the input rate (1.25×
/// for five minutes, 2× for an hour), so one blended cache-write number
/// cannot price a session that used both.
#[derive(Clone, Copy, Default)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    pub cache_write_1h: u64,
    pub cache_read: u64,
}

// Per-million-token prices. A provider returns one of these for each
// model it knows about; a model no table covers is priced by
// [`UNKNOWN_PRICING`] and reported, never guessed at.
#[derive(Clone, Copy, Debug)]
pub struct Pricing {
    pub input: f64,
    pub output: f64,
    /// 5-minute cache-write tier.
    pub cache_write: f64,
    /// 1-hour cache-write tier. Providers without a second TTL set this
    /// equal to `cache_write`.
    pub cache_write_1h: f64,
    pub cache_read: f64,
}

impl Pricing {
    /// Per-column dollar cost for a token count. The single arithmetic
    /// primitive — `price_columns` and the memoized `ModelRates` both
    /// route through it so float-summation ordering stays identical
    /// across cache build, totals, and report output.
    ///
    /// Both cache tiers land in the same (third) column: they are one
    /// line item on the bill and one column in every report, priced at
    /// two rates.
    pub fn columns(&self, t: Tokens) -> [f64; 4] {
        // Clamp: a provider claiming more 1h tokens than total cache
        // writes is contradicting itself, and the subtraction below would
        // underflow.
        let long_ttl = t.cache_write_1h.min(t.cache_write);
        let short_ttl = t.cache_write - long_ttl;
        [
            (t.input as f64) * self.input / 1_000_000.0,
            (t.output as f64) * self.output / 1_000_000.0,
            (long_ttl as f64).mul_add(self.cache_write_1h, (short_ttl as f64) * self.cache_write)
                / 1_000_000.0,
            (t.cache_read as f64) * self.cache_read / 1_000_000.0,
        ]
    }
}

/// Rates for a model no price table covers: zero across the board.
///
/// Zero is wrong, but wrong in a direction the totals make obvious. The
/// Sonnet-tier default it replaces was wrong *plausibly* — which is how
/// every `fable-5` token stayed billed at 30% of its real rate until a
/// ccusage diff caught it.
pub const UNKNOWN_PRICING: Pricing = Pricing {
    input: 0.0,
    output: 0.0,
    cache_write: 0.0,
    cache_write_1h: 0.0,
    cache_read: 0.0,
};

/// How confident a provider is in the rate it returned.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Resolution {
    /// Priced from a family-name match. No provider returns it — a
    /// missing model fetches `LiteLLM` or bills at $0 — but `--json`
    /// keeps "estimated" as a valid `resolution` value.
    Estimated,
    /// No table entry. Priced at zero (and, on a networked run, a
    /// `LiteLLM` fetch is attempted before the usage cache is kept).
    Unknown,
}

// Mutex rather than thread-local: pricing runs inside rayon's par_iter
// during cache builds, and every worker's findings feed one report.
static MODEL_RESOLUTIONS: OnceLock<Mutex<BTreeMap<String, Resolution>>> = OnceLock::new();

/// Record a model priced by something less certain than an exact hit.
pub fn note_model_resolution(name: &str, how: Resolution) {
    if name.is_empty() {
        return;
    }
    let map = MODEL_RESOLUTIONS.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Ok(mut guard) = map.lock() {
        // Worst verdict wins: a name resolved both ways across providers
        // is only as good as its weakest resolution.
        let slot = guard.entry(name.to_string()).or_insert(how);
        *slot = (*slot).max(how);
    }
}

/// Every model priced by heuristic or not priced at all, name-sorted.
pub fn model_resolutions() -> Vec<(String, Resolution)> {
    MODEL_RESOLUTIONS
        .get()
        .and_then(|m| m.lock().ok())
        .map(|g| g.iter().map(|(k, v)| (k.clone(), *v)).collect())
        .unwrap_or_default()
}

fn resolution_of(name: &str) -> Option<Resolution> {
    MODEL_RESOLUTIONS.get()?.lock().ok()?.get(name).copied()
}

pub(crate) fn has_unpriced_models() -> bool {
    !model_resolutions().is_empty()
}

pub(crate) fn clear_model_resolutions() {
    if let Some(m) = MODEL_RESOLUTIONS.get() {
        if let Ok(mut g) = m.lock() {
            g.clear();
        }
    }
}

// ── Source trait ──
//
// The only thing a new provider writes. Everything else — cache, agg,
// report — calls through these methods. A minimal new provider is four
// methods (id, display_name, logs_dir, parse_session) + a price table;
// the rest inherit sensible defaults.
pub trait Source: Sync + Send {
    /// Stable short id, e.g. "claude-code", "codex". Used as the cache
    /// filename stem and as the `--source` flag value. Must match one
    /// of the aliases accepted by `SourceKind::from_str`.
    fn id(&self) -> &'static str;

    /// Human-friendly label shown in report titles and error messages,
    /// e.g. "Claude Code", "Codex", "`OpenCode`".
    fn display_name(&self) -> &'static str;

    /// Directory where this provider's logs live by default. `None` when
    /// the platform doesn't expose a home dir (rare). Providers whose
    /// sessions aren't filesystem-rooted (e.g. a SQLite-backed provider)
    /// return the containing directory of the db.
    ///
    /// Scanners read [`Source::log_roots`], not this — the user can point
    /// a provider at other directories entirely.
    fn logs_dir(&self) -> Option<PathBuf>;

    /// Every directory to scan for this provider's logs.
    ///
    /// A configured override replaces `logs_dir()` outright rather than
    /// adding to it: pointing at an archive should report that archive,
    /// not silently blend it with whatever is in `$HOME`.
    fn log_roots(&self) -> Vec<PathBuf> {
        match log_root_override(self.id()) {
            Some(roots) => roots.to_vec(),
            None => self.logs_dir().into_iter().collect(),
        }
    }

    /// Binary cache file path. Default: `{cache_root}/{id()}.db`, or
    /// `{cache_root}/{id()}-{hash}.db` when the roots are overridden —
    /// two corpora under one filename would invalidate each other on
    /// every alternating run.
    fn cache_path(&self) -> Option<PathBuf> {
        let mut h: u64 = price_override_digest();
        if let Some(roots) = log_root_override(self.id()) {
            for r in roots {
                h ^= path_hash(r);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
        if h == 0 {
            return default_cache_path(self.id());
        }
        default_cache_path(&format!("{}-{h:016x}", self.id()))
    }

    /// Enumerate every session available from this provider without
    /// parsing. Default walks `logs_dir()` and yields every `*.jsonl`
    /// file. Providers with non-file layouts (`SQLite`, archive, etc.)
    /// override to synthesize one `SourceFile` per session, stashing
    /// whatever identity info they need in `path_hash` + `path`.
    fn scan_sources(&self) -> Vec<SourceFile> {
        let mut out = Vec::new();
        for root in self.log_roots() {
            out.extend(default_scan(&root));
        }
        out
    }

    /// Parse one session into canonical form. Takes the full `SourceFile`
    /// (not just its path) so providers can carry extra identity
    /// (rowid, archive index) through the scan → parse pipeline.
    ///
    /// Returns `None` only when the file can't be read or parsed at all. A
    /// readable session with zero billable lines should still return
    /// `Some` (an empty `ParsedSession`): the incremental cache validates
    /// by matching its session count to the scanned-file count, so a
    /// `None` for a file that keeps being scanned would force a full
    /// rebuild on every run.
    fn parse_session(&self, src: &SourceFile) -> Option<ParsedSession>;

    /// Extend `prev` — this session as of its last parse, with
    /// `prev.resume` set — by only the bytes appended since.
    ///
    /// Must produce exactly what [`Source::parse_session`] would for the
    /// whole file. `None` (the default) means "can't": the file no longer
    /// extends what `prev` parsed, or the provider doesn't support
    /// resuming, and the cache falls back to a full `parse_session`.
    fn parse_appended(&self, _src: &SourceFile, _prev: ParsedSession) -> Option<ParsedSession> {
        None
    }

    /// Parse one session's *message content* for the session browser.
    ///
    /// [`Source::parse_session`] feeds the aggregation cache and only
    /// needs token rows; this is the heavier second read that the TUI
    /// and web transcript views consume. Same allow-empty contract as
    /// `parse_session`: a readable log with nothing renderable returns
    /// `Some` with empty `messages` (the per-session cache stores that
    /// so the next run skips it cheaply), and `None` means the file
    /// couldn't be read at all.
    ///
    /// A provider that has no browsable transcript can return an empty
    /// `Session` unconditionally — it then contributes no sessions to
    /// the browser and drops out of the web bundle's source list, while
    /// still reporting usage through `parse_session`.
    fn parse_messages(&self, path: &Path) -> Option<crate::parse::Session>;

    /// [`Source::parse_messages`], plus where [`Source::parse_messages_tail`]
    /// can pick the log back up once it grows. The default offers no
    /// resume point, so the per-session cache reparses the whole log
    /// whenever it changes.
    fn parse_messages_resumable(
        &self,
        path: &Path,
    ) -> Option<(crate::parse::Session, Option<Resume>)> {
        self.parse_messages(path).map(|s| (s, None))
    }

    /// The messages appended to `path` since `prev`, a resume point from
    /// [`Source::parse_messages_resumable`] or an earlier tail parse,
    /// with where the next tail starts. The returned header fields cover
    /// the tail alone.
    ///
    /// Folded onto the earlier parse, the result must equal a
    /// `parse_messages_resumable` of the whole file. `None` (the
    /// default) means "can't", and the caller reparses the whole log.
    fn parse_messages_tail(
        &self,
        _path: &Path,
        _prev: Resume,
    ) -> Option<(crate::parse::Session, Option<Resume>)> {
        None
    }

    /// Bucket key grouping one session into a browser "project".
    ///
    /// The default is the file's parent directory, which is right for
    /// providers that store one directory per project. Providers with a
    /// flat log layout override — Codex writes everything under
    /// `YYYY/MM/DD/`, so keying on the directory would invent one
    /// project per calendar day.
    fn project_key(&self, path: &Path, _cwd: Option<&str>) -> String {
        path.parent().unwrap_or(path).to_string_lossy().into_owned()
    }

    /// Pricing for a given model, honoring the user's config overrides.
    ///
    /// Not implemented by providers — they write [`Source::base_price`].
    /// Applying overrides here rather than in each provider is what
    /// guarantees a new provider picks them up for free instead of
    /// quietly ignoring the config.
    fn price(&self, model: Option<&str>) -> &Pricing {
        if let Some(name) = model {
            if let Some(p) = price_override(name) {
                return p;
            }
        }
        self.base_price(model)
    }

    /// This provider's own rate for a model. `None` means "unknown
    /// model" — the implementation decides the fallback.
    fn base_price(&self, model: Option<&str>) -> &Pricing;

    /// Normalize a model name for display (strip vendor prefix, date
    /// suffix, etc.). `"claude-opus-4-6-20251205"` → `"opus-4-6"`. Returns
    /// `Cow::Borrowed` when no transformation is needed, so providers
    /// whose names are already canonical pay no allocation.
    fn normalize_model<'a>(&self, model: &'a str) -> Cow<'a, str>;

    /// Should this model be skipped entirely when aggregating? Default
    /// keeps everything; providers that emit pseudo-models (e.g.
    /// Claude's `<synthetic>` compaction) override to filter.
    fn skip_model(&self, _model: &str) -> bool {
        false
    }

    /// Price tokens against this provider's rate table, returning the
    /// per-column dollar cost (`input`, `output`, `cache_write`, `cache_read`).
    /// Single arithmetic source of truth — every cost-producing site
    /// (cache build, per-session totals, JSON output) routes through
    /// this method so floating-point ordering stays identical.
    fn price_columns(&self, model: Option<&str>, t: Tokens) -> [f64; 4] {
        self.price(model).columns(t)
    }

    /// Sum-of-columns convenience for callers that don't need the split.
    fn compute_cost(&self, model: Option<&str>, t: Tokens) -> f64 {
        self.price_columns(model, t).iter().sum()
    }
}

// ── Per-model rate memoization ──

/// Per-model rate cache, indexed by the cache's `model_id`.
///
/// Resolves each interned model's pricing + skip flag exactly once. The
/// `LiteLLM` lookup (candidate-list allocation + boundary substring scan
/// over ~20k keys) is the expensive part of pricing and is identical for
/// every line of a given model, so the per-line aggregation loops resolve
/// through this table — one lookup per distinct model, not one per line.
pub struct ModelRates {
    pricing: Vec<Pricing>,
    skip: Vec<bool>,
    /// No table priced the model (it bills at zero).
    unpriced: Vec<bool>,
    unknown: Pricing,
}

/// One model's resolved rate, as [`ModelRates::resolved`] hands it out
/// for storage and [`ModelRates::from_resolved`] takes it back.
#[derive(Clone, Copy)]
pub struct ResolvedRate {
    pub pricing: Pricing,
    pub skip: bool,
    pub unpriced: bool,
}

fn resolve<S: Source + ?Sized>(source: &S, model: &str) -> ResolvedRate {
    // Skipped models are never priced. `<synthetic>` isn't a real model
    // and has no rate anywhere, so pricing it would report it as unpriced
    // on every run — a warning about a line the report deliberately drops.
    if source.skip_model(model) {
        return ResolvedRate {
            pricing: UNKNOWN_PRICING,
            skip: true,
            unpriced: false,
        };
    }
    let pricing = *source.price(Some(model));
    ResolvedRate {
        pricing,
        skip: false,
        // A provider notes each model it couldn't price while pricing it.
        unpriced: resolution_of(model) == Some(Resolution::Unknown),
    }
}

impl ModelRates {
    pub fn build<S: Source + ?Sized>(source: &S, models: &[String]) -> Self {
        Self::build_with_prior(source, models, &rustc_hash::FxHashMap::default())
    }

    /// [`ModelRates::build`], taking a model's rate from `prior` (rates
    /// resolved earlier under the same price tables) instead of resolving
    /// it again. Resolving any model the bundled table lacks loads
    /// `prices.json`, so a rebuild that only appended rows to known
    /// models then never parses it.
    pub fn build_with_prior<S: Source + ?Sized>(
        source: &S,
        models: &[String],
        prior: &rustc_hash::FxHashMap<String, ResolvedRate>,
    ) -> Self {
        let rates: Vec<ResolvedRate> = models
            .iter()
            .map(|m| prior.get(m).copied().unwrap_or_else(|| resolve(source, m)))
            .collect();
        Self::from_resolved(models, &rates, *source.price(None))
    }

    /// Rates resolved earlier for `models` (same order), plus the
    /// no-model rate. Notes each unpriced model, as resolving it afresh
    /// would, so the report's unpriced-models note is unchanged.
    pub fn from_resolved(models: &[String], rates: &[ResolvedRate], unknown: Pricing) -> Self {
        for (m, r) in models.iter().zip(rates) {
            if r.unpriced {
                note_model_resolution(m, Resolution::Unknown);
            }
        }
        Self {
            pricing: rates.iter().map(|r| r.pricing).collect(),
            skip: rates.iter().map(|r| r.skip).collect(),
            unpriced: rates.iter().map(|r| r.unpriced).collect(),
            unknown,
        }
    }

    /// Each model id's rate, in id order, and the no-model rate.
    pub fn resolved(&self) -> (Vec<ResolvedRate>, Pricing) {
        let rates = self
            .pricing
            .iter()
            .zip(&self.skip)
            .zip(&self.unpriced)
            .map(|((p, s), u)| ResolvedRate {
                pricing: *p,
                skip: *s,
                unpriced: *u,
            })
            .collect();
        (rates, self.unknown)
    }

    /// `mid == u16::MAX` means "no model" — never skipped (matches the
    /// `model_name.is_some_and(skip_model)` shape it replaces).
    pub fn skip(&self, mid: u16) -> bool {
        mid != u16::MAX && self.skip.get(mid as usize).copied().unwrap_or(false)
    }

    /// Per-column cost for `mid`'s rate. `u16::MAX` (or an out-of-range
    /// id) falls back to the provider's unknown-model pricing — identical
    /// to `price_columns(None, …)`.
    pub fn columns(&self, mid: u16, t: Tokens) -> [f64; 4] {
        let p = if mid == u16::MAX {
            &self.unknown
        } else {
            self.pricing.get(mid as usize).unwrap_or(&self.unknown)
        };
        p.columns(t)
    }
}

// ── Default implementations composed from id() + logs_dir() ──

/// Per-provider cache location. `~/.claude/ccaudit-cache/{id}.db`. The
/// shared parent directory is deliberate — reusing the dir keeps us out
/// of $HOME's top level while letting multiple providers coexist.
pub fn default_cache_path(id: &str) -> Option<PathBuf> {
    dirs::home_dir().map(|h| {
        h.join(".claude")
            .join("ccaudit-cache")
            .join(format!("{id}.db"))
    })
}

/// Max directory depth below `logs_dir` for a session file.
///
/// Claude Code nests subagent transcripts at `<project>/<uuid>/subagents/
/// agent-*.jsonl` (depth 4) and workflow agents at depth 6. 8 clears both
/// with headroom, and bounds the walk against symlink cycles.
pub const MAX_SCAN_DEPTH: usize = 8;

/// Portable `logs_dir` walk.
///
/// Recurses to [`MAX_SCAN_DEPTH`], collecting every `*.jsonl` with its
/// (mtime, size) fingerprint. Platform-specific overrides must match this
/// traversal or the two disagree on which sessions exist.
pub fn default_scan(dir: &Path) -> Vec<SourceFile> {
    let mut out: Vec<SourceFile> = Vec::with_capacity(256);
    #[cfg(unix)]
    scan_unix::scan(dir, MAX_SCAN_DEPTH, &mut out);
    #[cfg(not(unix))]
    scan_dir_recursive(dir, MAX_SCAN_DEPTH, &mut out);
    out
}

// The `std::fs` walk — what `scan_unix` reproduces with fd-relative
// lookups, and the reference its test compares against.
//
// Both are sequential on purpose: a rayon fan-out saves ~1.7 ms of wall
// time on a 350-directory tree but quadruples CPU time (idle workers
// spinning, kernel lookup contention) — a poor trade for `statusline`,
// which a live session invokes on every update.
#[cfg(any(not(unix), test))]
fn scan_dir_recursive(dir: &Path, depth_left: usize, out: &mut Vec<SourceFile>) {
    if depth_left == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        // The entry's own type (no symlink follow), from readdir's d_type
        // where the filesystem reports it. Project trees hold several
        // non-JSONL files per session (tool-result dumps, images), so
        // only `*.jsonl` pays for a stat.
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            scan_dir_recursive(&e.path(), depth_left - 1, out);
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        out.push(SourceFile {
            path_hash: path_hash(&p),
            path: p,
            mtime,
            size: meta.len(),
        });
    }
}

// ── Log-root overrides ──
//
// Set once at startup from `--logs-dir` / the config file, then read by
// every `log_roots()` call. A process global rather than a field on the
// provider because the `Source` impls are zero-sized singletons handed
// out as `&'static dyn Source`; threading the paths through every call
// site instead would touch the cache, parse, report and web layers to
// carry something only the scanner needs.

static LOG_ROOTS: OnceLock<Vec<(String, Vec<PathBuf>)>> = OnceLock::new();

/// Install per-source log-root overrides. Only the first call takes
/// effect, which is the one `main` makes before any scan.
pub fn set_log_roots(roots: Vec<(String, Vec<PathBuf>)>) {
    let _ = LOG_ROOTS.set(roots);
}

/// Configured roots for `id`, or `None` to use the provider's default.
/// Linear scan over a list that holds one entry per provider.
fn log_root_override(id: &str) -> Option<&'static [PathBuf]> {
    LOG_ROOTS
        .get()?
        .iter()
        .find(|(k, _)| k == id)
        .map(|(_, v)| v.as_slice())
}

// ── Price overrides ──
//
// Config-supplied rates, keyed on the raw model name from the logs. Read
// on every `price()` call, so the list stays small — one entry per model
// the user chose to correct, not a copy of the LiteLLM table.

static PRICE_OVERRIDES: OnceLock<Vec<(String, Pricing)>> = OnceLock::new();

/// Install per-model price overrides. Only the first call takes effect,
/// which is the one `main` makes before any pricing happens.
pub fn set_price_overrides(prices: Vec<(String, Pricing)>) {
    let _ = PRICE_OVERRIDES.set(prices);
}

fn price_override(model: &str) -> Option<&'static Pricing> {
    PRICE_OVERRIDES
        .get()?
        .iter()
        .find(|(k, _)| k == model)
        .map(|(_, p)| p)
}

/// Digest of the active price overrides, or 0 when there are none.
///
/// Costs are baked into the aggregation cache at build time, so the
/// cache filename has to change when the rates do.
pub fn price_override_digest() -> u64 {
    let Some(list) = PRICE_OVERRIDES.get() else {
        return 0;
    };
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (model, p) in list {
        for b in model.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        for v in [
            p.input,
            p.output,
            p.cache_write,
            p.cache_write_1h,
            p.cache_read,
        ] {
            for b in v.to_bits().to_le_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    h
}

// ── Source registry ──
//
// Every provider we support appears once in `SourceKind` + `pick()`.
// CLI resolves `--source NAME` to a SourceKind, then `pick` hands back
// the singleton trait object. Adding a new provider is three lines
// here plus the provider file.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SourceKind {
    #[default]
    ClaudeCode,
    Codex,
}

impl SourceKind {
    /// Every provider ccaudit knows about, in display order. Single
    /// source of truth for the web bundle's source list — a provider
    /// added to `pick` but missed here would silently never appear in
    /// the browser's dropdown.
    pub const ALL: [Self; 2] = [Self::ClaudeCode, Self::Codex];
}

impl std::str::FromStr for SourceKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "claude-code" | "claude" | "cc" => Ok(Self::ClaudeCode),
            "codex" | "openai" | "cdx" => Ok(Self::Codex),
            other => Err(format!(
                "unknown source {other:?}; known: claude-code (aliases: claude, cc), codex (aliases: openai, cdx)"
            )),
        }
    }
}

/// Rendering-only provider for a cross-source union (`--all`).
///
/// A union has no log directory and no rate table of its own: the rows
/// were already priced by each contributing provider and their model
/// names already shortened by whichever provider produced them. So the
/// methods below are not stubs — they state exactly that. `logs_dir` is
/// `None` because a union owns no files, `normalize_model` is identity
/// because the names arrive pre-normalized, and `base_price` is zero
/// because nothing routed through here is ever priced again.
pub struct Union;

/// Rate table for [`Union`]. Never applied — a merged rollup carries
/// costs computed by the contributing providers — but a real zero is a
/// safer answer than a plausible-looking guess if it ever were.
static UNION_ZERO_RATE: Pricing = Pricing {
    input: 0.0,
    output: 0.0,
    cache_write: 0.0,
    cache_write_1h: 0.0,
    cache_read: 0.0,
};

impl Source for Union {
    fn id(&self) -> &'static str {
        "all"
    }

    fn display_name(&self) -> &'static str {
        "All providers"
    }

    fn logs_dir(&self) -> Option<PathBuf> {
        None
    }

    fn parse_session(&self, _src: &SourceFile) -> Option<ParsedSession> {
        None
    }

    fn parse_messages(&self, _path: &Path) -> Option<crate::parse::Session> {
        None
    }

    fn base_price(&self, _model: Option<&str>) -> &Pricing {
        &UNION_ZERO_RATE
    }

    fn normalize_model<'a>(&self, model: &'a str) -> Cow<'a, str> {
        Cow::Borrowed(model)
    }
}

/// Resolve a `SourceKind` to its singleton `Source` impl.
pub fn pick(kind: SourceKind) -> &'static dyn Source {
    match kind {
        SourceKind::ClaudeCode => &claude_code::ClaudeCode,
        SourceKind::Codex => &codex::Codex,
    }
}

// ── Shared utilities (provider-agnostic) ──

/// FNV-1a 64-bit hash. Used as the canonical msg-id and path key
/// across the cache layer — collision risk negligible at our volumes,
/// zero allocation per call.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// FNV-1a hash of a path's UTF-8 representation. Stable across runs
/// for the same path string; used to identify cached sessions.
pub fn path_hash(p: &Path) -> u64 {
    fnv1a(p.to_string_lossy().as_bytes())
}

/// Days since 1970-01-01 UTC for the given timestamp.
pub fn day_from_ts(ts: DateTime<Utc>) -> i32 {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap_or_default();
    ts.date_naive().signed_duration_since(epoch).num_days() as i32
}

/// Inverse of `day_from_ts` — `NaiveDate` for a day-since-epoch index.
pub fn day_to_date(days: i32) -> NaiveDate {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap_or_default();
    epoch
        .checked_add_signed(chrono::Duration::days(i64::from(days)))
        .unwrap_or(epoch)
}

/// Drop the leading `Users/<name>/` (macOS) or `home/<name>/` (Linux)
/// from a tokenized path.
///
/// Both Claude Code (dash-separated dir name like `-Users-me-code-foo`)
/// and Codex (slash-separated `cwd` like `/Users/me/code/foo`) share
/// this display rule once each provider tokenizes its native shape.
/// Returns `None` if the path doesn't match the `<home-root>/<name>/<rest>`
/// form so callers can fall back to the raw string.
pub fn prettify_user_path(parts: &[&str]) -> Option<String> {
    let head = parts.first().copied()?;
    if parts.len() > 2 && (head == "Users" || head == "home") {
        return parts.get(2..).map(|s| s.join("/"));
    }
    None
}

/// Strip a leading `/`, split on `/`, and run [`prettify_user_path`].
/// Falls back to the raw `cwd` string if it isn't shaped like a home dir.
pub fn prettify_cwd(cwd: &str) -> String {
    let parts: Vec<&str> = cwd.trim_start_matches('/').split('/').collect();
    prettify_user_path(&parts).unwrap_or_else(|| cwd.to_string())
}

/// Replace control characters with spaces.
///
/// Shared by the providers so a session display name stored in the cache
/// is clean regardless of which provider produced it (renderers can still
/// defensively re-escape).
pub fn sanitize_control(s: &str) -> String {
    if !s.contains(|c: char| c.is_control()) {
        return s.to_string();
    }
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::float_cmp)]
mod tests {
    use super::{Pricing, Source, Tokens};

    /// `builtin_price` binary-searches this; unsorted means silent misses.
    #[test]
    fn builtin_table_is_sorted_and_populated() {
        let table = super::price_table::BUILTIN;
        assert!(
            table.len() > 10,
            "generated price table looks truncated: {} entries",
            table.len()
        );
        assert!(
            table.windows(2).all(|w| match w {
                [a, b] => a.0 < b.0,
                _ => true,
            }),
            "price table must be strictly sorted by key for binary search"
        );
    }

    /// The fd-relative Unix walk must see exactly what the `std::fs` one
    /// does, in the same order: the cache validates by session count, and
    /// build order breaks `started_at` ties.
    #[cfg(unix)]
    #[test]
    fn unix_scan_matches_std_walk() {
        use std::fs;
        let root = tempfile::tempdir().expect("tempdir");
        let r = root.path();
        let touch = |rel: &str, body: &str| {
            let p = r.join(rel);
            fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            fs::write(p, body).expect("write");
        };
        touch("proj-a/s1.jsonl", "{}\n");
        touch("proj-a/s2.jsonl", "");
        touch("proj-a/notes.md", "x");
        touch("proj-a/tool-results/out.txt", "x");
        touch("proj-a/u1/subagents/agent-1.jsonl", "{}\n{}\n");
        touch("proj-b/.jsonl", "hidden, no extension");
        touch("proj-b/UPPER.JSONL", "wrong case");
        touch("proj-b/s3.jsonl.bak", "not jsonl");
        // MAX_SCAN_DEPTH = 8 lists `f` (the 8th level) but not `g`.
        touch("proj-b/a/b/c/d/e/f/deepest.jsonl", "{}\n");
        touch("proj-b/a/b/c/d/e/f/g/too-deep.jsonl", "{}\n");
        touch("elsewhere/linked.jsonl", "{}\n");
        std::os::unix::fs::symlink(r.join("elsewhere"), r.join("proj-c")).expect("dir symlink");
        std::os::unix::fs::symlink(r.join("proj-a/s1.jsonl"), r.join("proj-b/link.jsonl"))
            .expect("file symlink");

        let key = |v: &[super::SourceFile]| -> Vec<(std::path::PathBuf, u64, u64, u64)> {
            v.iter()
                .map(|s| (s.path.clone(), s.path_hash, s.mtime, s.size))
                .collect()
        };
        let std_walk = || {
            let mut v = Vec::new();
            super::scan_dir_recursive(r, super::MAX_SCAN_DEPTH, &mut v);
            key(&v)
        };
        let snap_dir = tempfile::tempdir().expect("tempdir");
        let snap = snap_dir.path().join("scan.bin");
        // (listed anything?, result)
        let fd_walk = || {
            let mut v = Vec::new();
            let listed =
                super::scan_unix::scan_with_snapshot(r, super::MAX_SCAN_DEPTH, &mut v, Some(&snap));
            (listed, v)
        };

        let (listed, first) = fd_walk();
        assert!(listed);
        assert_eq!(key(&first), std_walk(), "first walk, no snapshot");
        let found = |suffix: &str| first.iter().any(|s| s.path.ends_with(suffix));
        assert!(
            found("subagents/agent-1.jsonl"),
            "nested sessions are found"
        );
        assert!(found("f/deepest.jsonl"), "the 8th level is listed");
        assert!(!found("too-deep.jsonl"), "the 9th level is not");
        assert!(
            !first
                .iter()
                .any(|s| s.path.starts_with(r.join("proj-c")) || s.path.ends_with("link.jsonl")),
            "symlinks aren't followed"
        );
        assert_eq!(first.len(), 5);

        // A coarse-timestamp filesystem can add an entry in the same tick
        // as the listing, leaving the mtime as recorded. Simulated by
        // restoring the mtime; a just-listed directory isn't trusted, so
        // the file is still found.
        let proj_a = r.join("proj-a");
        let recorded = fs::metadata(&proj_a)
            .and_then(|m| m.modified())
            .expect("mtime");
        touch("proj-a/same-tick.jsonl", "{}\n");
        fs::File::open(&proj_a)
            .and_then(|f| f.set_modified(recorded))
            .expect("restore mtime");
        let (_, same_tick) = fd_walk();
        assert_eq!(
            key(&same_tick),
            std_walk(),
            "entry added within the mtime tick"
        );
        fs::remove_file(r.join("proj-a/same-tick.jsonl")).expect("rm");

        // Freshly written directories are too recent to trust; age them
        // all so the snapshot's listings get reused.
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_hours(1);
        let age_dirs = || {
            for e in walk_dirs(r) {
                fs::File::open(&e)
                    .and_then(|f| f.set_modified(hour_ago))
                    .expect("age dir");
            }
        };
        age_dirs();
        let (listed, _) = fd_walk();
        assert!(listed, "aged mtimes differ from the recorded ones");
        let (listed, replayed) = fd_walk();
        assert!(!listed, "nothing changed: every listing is reused");
        assert_eq!(key(&replayed), std_walk(), "replayed walk");

        // An append changes the file, not its directory.
        fs::write(r.join("proj-a/s2.jsonl"), "{}\n{}\n{}\n").expect("append");
        let (listed, after_append) = fd_walk();
        assert!(!listed);
        assert_eq!(
            key(&after_append),
            std_walk(),
            "append seen through a reused listing"
        );

        // A new or removed file changes its directory's mtime.
        touch("proj-a/u1/subagents/agent-2.jsonl", "{}\n");
        fs::remove_file(r.join("proj-b/a/b/c/d/e/f/deepest.jsonl")).expect("rm");
        let (listed, after_change) = fd_walk();
        assert!(listed);
        assert_eq!(key(&after_change), std_walk(), "added + removed files");
        assert_eq!(after_change.len(), 5);
    }

    /// Every directory under `root` (not following symlinks), root included.
    #[cfg(unix)]
    fn walk_dirs(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = vec![root.to_path_buf()];
        let mut i = 0;
        while let Some(d) = out.get(i).cloned() {
            for e in std::fs::read_dir(&d).expect("read_dir").flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    out.push(e.path());
                }
            }
            i += 1;
        }
        out
    }

    /// `fable-5` carries no family token, so any family-name fallback
    /// would bill it at the Sonnet tier — 30% of true cost.
    #[test]
    fn fable_is_priced_from_the_table_not_a_family_guess() {
        let p = super::claude_code::ClaudeCode.price(Some("claude-fable-5-20260601"));
        assert_eq!(p.input, 10.0, "fable-5 input rate");
        assert_eq!(p.output, 50.0, "fable-5 output rate");
        assert_eq!(p.cache_write, 12.5, "fable-5 5-minute cache write");
        assert_eq!(p.cache_write_1h, 20.0, "fable-5 1-hour cache write");
        assert_eq!(p.cache_read, 1.0, "fable-5 cache read");
        // Exact table hit after the date suffix is stripped — not a guess.
        assert!(
            !super::model_resolutions()
                .iter()
                .any(|(n, _)| n.contains("fable")),
            "an exact table hit must not be reported as estimated or unknown"
        );
    }

    #[test]
    fn fable_5_1_and_opus_5_5_are_in_the_builtin_table() {
        let fable = super::prices::builtin_price("claude-fable-5-1")
            .expect("fable-5-1 must be in the baked-in table");
        assert_eq!(fable.input, 10.0);
        assert_eq!(fable.output, 50.0);
        assert_eq!(
            fable.cache_read, 0.25,
            "Fable 5.1 cache hits are 0.025× input"
        );
        let opus = super::prices::builtin_price("claude-opus-5-5")
            .expect("opus-5-5 must be in the baked-in table");
        assert_eq!(opus.input, 4.0);
        assert_eq!(opus.output, 20.0);
        assert_eq!(opus.cache_read, 0.20, "Opus 5.5 cache hits are 0.05× input");
        // Dated log names strip to the same keys.
        assert_eq!(
            super::prices::builtin_price("claude-opus-5-5-20260922").map(|p| p.cache_read),
            Some(0.20)
        );
    }

    /// An opus-shaped name that no table knows must be $0, not a
    /// family-tier guess (which would bill Opus 5.5 as Opus 5).
    #[test]
    fn unknown_opus_shaped_name_is_not_estimated() {
        let name = "claude-opus-99-not-in-any-table";
        let p = super::claude_code::ClaudeCode.price(Some(name));
        assert_eq!(p.input, 0.0);
        assert_eq!(p.cache_read, 0.0);
        let found = super::model_resolutions();
        assert!(
            found
                .iter()
                .any(|(n, r)| n == name && *r == super::Resolution::Unknown),
            "unpriced opus-shaped name must be unknown, not estimated: {found:?}"
        );
        assert!(
            !found
                .iter()
                .any(|(_, r)| *r == super::Resolution::Estimated),
            "no model may be family-estimated: {found:?}"
        );
    }

    /// A model no table knows is zeroed and named, not billed at
    /// whichever tier the match arms happened to end on.
    #[test]
    fn unrecognized_model_prices_at_zero_and_is_reported() {
        let name = "some-vendor-model-that-does-not-exist-9";
        let p = super::claude_code::ClaudeCode.price(Some(name));
        assert_eq!(p.input, 0.0);
        assert_eq!(p.output, 0.0);
        assert_eq!(p.cache_read, 0.0);
        let found = super::model_resolutions();
        assert!(
            found
                .iter()
                .any(|(n, r)| n == name && *r == super::Resolution::Unknown),
            "unpriced model must be reported: {found:?}"
        );
    }

    // Claude Opus 4.x, mirroring `claude_code::OPUS`.
    const OPUS: Pricing = Pricing {
        input: 5.0,
        output: 25.0,
        cache_write: 6.25,
        cache_write_1h: 10.0,
        cache_read: 0.50,
    };

    /// Cache writes bill at two rates, and the 1-hour count is a subset
    /// of the total rather than an amount on top of it.
    ///
    /// Reading only `cache_creation_input_tokens` and pricing all of it
    /// at the 5-minute rate under-reported real spend by 5.6% on a
    /// year of local logs, so this pins the split, not just the sum.
    #[test]
    fn cache_writes_price_per_ttl() {
        let short_ttl = OPUS.columns(Tokens {
            cache_write: 1_000_000,
            ..Tokens::default()
        });
        assert_eq!(short_ttl[2], 6.25);

        let long_ttl = OPUS.columns(Tokens {
            cache_write: 1_000_000,
            cache_write_1h: 1_000_000,
            ..Tokens::default()
        });
        assert_eq!(long_ttl[2], 10.0, "a full 1h write bills at 2x input");

        let mixed = OPUS.columns(Tokens {
            cache_write: 1_000_000,
            cache_write_1h: 400_000,
            ..Tokens::default()
        });
        assert_eq!(
            mixed[2], 7.75,
            "600k at 6.25/M plus 400k at 10.0/M — the 1h count is part of the total, not extra"
        );
    }

    /// A provider reporting more 1h tokens than total cache writes is
    /// contradicting itself; clamp rather than bill the excess or
    /// underflow the 5-minute remainder.
    #[test]
    fn nonsensical_1h_share_is_clamped() {
        let over = OPUS.columns(Tokens {
            cache_write: 1_000_000,
            cache_write_1h: 5_000_000,
            ..Tokens::default()
        });
        assert_eq!(over[2], 10.0);
    }

    /// Providers with one cache tier set both rates equal, so the split
    /// is a no-op for them however the tokens are attributed.
    #[test]
    fn single_tier_providers_are_unaffected() {
        let gpt5 = Pricing {
            input: 1.25,
            output: 10.0,
            cache_write: 1.25,
            cache_write_1h: 1.25,
            cache_read: 0.125,
        };
        let split = Tokens {
            cache_write: 800_000,
            cache_write_1h: 800_000,
            ..Tokens::default()
        };
        let flat = Tokens {
            cache_write: 800_000,
            ..Tokens::default()
        };
        assert_eq!(gpt5.columns(flat)[2], gpt5.columns(split)[2]);
    }
}

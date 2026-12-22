// Source: per-provider log schema + pricing.
//
// Every upstream (Claude Code, Codex, Pi, OpenCode, Amp, …) writes JSONL
// in its own shape with its own model names and its own pricing. The
// `Source` trait hides all of that from the cache + aggregation + report
// layers so they stay provider-agnostic.

use crate::usage::{Pricing, Tokens};
use chrono::NaiveDate;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub mod claude_code;
pub mod codex;
pub mod price_table;
pub mod prices;

#[cfg(unix)]
mod scan_unix;

// ── Canonical records ──
// What every layer above `source` sees. Providers produce them.

/// One log's usage, or that of the lines a log gained.
#[derive(Default)]
pub struct ParsedSession {
    /// Unix seconds of the first message that carries a timestamp.
    pub started_ts: Option<i64>,
    /// First model named; stands in for calls that name none.
    pub model: Option<String>,
    /// First working directory recorded.
    pub cwd: Option<String>,
    pub lines: Vec<ParsedLine>,
    /// Where [`Source::parse_appended`] can pick this log back up once it
    /// grows. `None` when the provider can't resume it, or the parse ended
    /// on a line that may still be mid-write.
    pub resume: Option<Resume>,
}

/// One log line that reports usage.
pub struct ParsedLine {
    pub ts: i64,
    /// Equal for lines describing the same API call, in any log.
    pub msg_id_hash: Option<u64>,
    pub model: Option<String>,
    pub tokens: Tokens,
}

/// A point in an append-only log up to which everything is accounted for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resume {
    /// Byte offset just past the last line consumed; never 0.
    pub offset: u64,
    /// `fnv1a` of the [`RESUME_WINDOW`] bytes ending at `offset`. A
    /// mismatch means the file was rewritten, not appended to.
    pub tail_hash: u64,
}

/// Bytes before a resume offset that must be unchanged for an append.
pub const RESUME_WINDOW: u64 = 4096;

#[derive(Clone)]
pub struct SourceFile {
    pub path: PathBuf,
    pub path_hash: u64,
    pub mtime: u64,
    pub size: u64,
}

/// What a provider can say about a model's price.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rate {
    Priced(Pricing),
    /// In no price table. Bills at $0 and is named in the report: a zero
    /// is visibly wrong where a guess from a similar model wouldn't be.
    Unpriced,
    /// Not a real model; its calls don't count.
    Skipped,
}

// ── Source trait ──
//
// The only thing a new provider writes. Everything else — cache, agg,
// report — calls through these methods.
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

    /// Parse only the lines `src` gained since `from`, a resume point an
    /// earlier parse of it returned.
    ///
    /// Folded onto that parse, the result must equal a
    /// [`Source::parse_session`] of the whole file. `None` (the default)
    /// means "can't": the file no longer extends what was parsed, or the
    /// provider doesn't resume. The caller then parses the whole log.
    fn parse_appended(&self, _src: &SourceFile, _from: Resume) -> Option<ParsedSession> {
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

    /// What makes two sessions the same project.
    ///
    /// Every view groups by this, so they agree on what a project is.
    /// `cwd` is the directory the session was run in, when recorded.
    fn project_key(&self, path: &Path, cwd: Option<&str>) -> String;

    /// The name to show for the project `key`, given every directory its
    /// sessions were run in.
    fn project_name(&self, key: &str, cwds: &BTreeSet<&str>) -> String;

    /// The command that reopens the session logged at `path`, or `None`
    /// when the provider has none.
    fn resume_command(&self, session: &crate::parse::Session) -> Option<Vec<String>>;

    /// `model`'s rate, with the user's config overrides applied.
    ///
    /// Not implemented by providers — they write [`Source::base_price`].
    fn rate(&self, model: &str) -> Rate {
        if self.skip_model(model) {
            return Rate::Skipped;
        }
        price_override(model)
            .or_else(|| self.base_price(model))
            .map_or(Rate::Unpriced, |p| Rate::Priced(*p))
    }

    /// This provider's own price for a model it knows.
    fn base_price(&self, model: &str) -> Option<&Pricing>;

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

static LOG_ROOTS: OnceLock<Vec<(SourceKind, Vec<PathBuf>)>> = OnceLock::new();

/// Install per-source log-root overrides. Only the first call takes
/// effect, which is the one `main` makes before any scan.
pub fn set_log_roots(roots: Vec<(SourceKind, Vec<PathBuf>)>) {
    let _ = LOG_ROOTS.set(roots);
}

/// Configured roots for `id`, or `None` to use the provider's default.
/// Linear scan over a list that holds one entry per provider.
fn log_root_override(id: &str) -> Option<&'static [PathBuf]> {
    LOG_ROOTS
        .get()?
        .iter()
        .find(|(k, _)| pick(*k).id() == id)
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
/// Part of the cache filename, so runs with and without a config don't
/// invalidate each other's cache.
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
#[serde(try_from = "String")]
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

impl TryFrom<String> for SourceKind {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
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

/// The date `days` after 1970-01-01.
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::float_cmp)]
mod tests {
    use super::{Pricing, Rate, Source};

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
    /// does: the cache validates by session count.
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

        // A directory that can't be read once is read as soon as it can.
        let locked = r.join("proj-b/a");
        let set_mode = |mode| {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).expect("chmod");
        };
        fs::remove_file(&snap).expect("rm snapshot");
        set_mode(0o000);
        let (_, while_locked) = fd_walk();
        set_mode(0o755);
        let (_, unlocked) = fd_walk();
        assert_eq!(while_locked.len(), 4);
        assert_eq!(key(&unlocked), std_walk(), "read once it is readable");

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

    #[test]
    fn dated_names_price_as_their_model() {
        let rate = super::claude_code::ClaudeCode.rate("claude-fable-5-20260601");
        assert_eq!(
            rate,
            Rate::Priced(Pricing {
                input: 10.0,
                output: 50.0,
                cache_write: 12.5,
                cache_write_1h: 20.0,
                cache_read: 1.0,
            })
        );
    }

    #[test]
    fn fable_5_1_and_opus_5_5_are_in_the_builtin_table() {
        let fable = super::prices::builtin_price("claude-fable-5-1").expect("fable-5-1");
        assert_eq!(
            (fable.input, fable.output, fable.cache_read),
            (10.0, 50.0, 0.25)
        );
        let opus = super::prices::builtin_price("claude-opus-5-5").expect("opus-5-5");
        assert_eq!(
            (opus.input, opus.output, opus.cache_read),
            (4.0, 20.0, 0.20)
        );
    }

    /// A name no table has is unpriced, even one shaped like a model that
    /// is: a family-tier guess would bill it plausibly and wrongly.
    #[test]
    fn unknown_models_are_unpriced_not_estimated() {
        for name in ["claude-opus-99-not-in-any-table", "some-vendor-model-9"] {
            assert_eq!(
                super::claude_code::ClaudeCode.rate(name),
                Rate::Unpriced,
                "{name}"
            );
        }
        assert_eq!(
            super::claude_code::ClaudeCode.rate("<synthetic>"),
            Rate::Skipped
        );
    }
}

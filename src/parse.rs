use crate::source::{Resume, Source, SourceFile};
use crate::usage::{ModelUsage, Tokens, Usage};
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

// ── Public types ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    pub sessions: Vec<Session>,
    pub total_tokens: u64,
    pub last_active: Option<DateTime<Utc>>,
    // Sums over `sessions`, which don't change once loaded, so a list of
    // projects needn't add them up on every redraw.
    pub total_msgs: u64,
    pub total_dur_ms: u64,
    pub total_cost: f64,
}

/// One session: its header, and its messages once asked for.
///
/// The per-session cache stores the serialized fields as the header and
/// `messages` separately. Usage comes from the usage cache, which is where
/// duplicates are dropped and prices applied.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub summary: Option<String>,
    pub first_user_msg: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub turn_count: usize,
    pub model: Option<String>,
    /// Number of messages in the `.msgs` blob. Persisted so the
    /// projects-list views can render counts without touching the blob.
    pub msg_count: u32,
    /// Working directory recorded in the JSONL (`cwd` field on user/assistant
    /// lines). Authoritative source for the project's real filesystem path —
    /// the parent directory's dash-encoded name (`-Users-me-code-foo-bar`)
    /// is ambiguous when the real path contains hyphens.
    #[serde(default)]
    pub cwd: Option<String>,

    // ── Not stored with the header ──
    /// The log this session was read from.
    #[serde(skip)]
    pub file_path: PathBuf,
    /// Empty after a header-only load. Call `ensure_messages_loaded` (or
    /// reparse) before iterating content.
    #[serde(skip)]
    pub messages: Vec<Message>,
    /// Time of the last API call.
    #[serde(skip)]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub usage: Usage,
    /// `usage` by model, largest cost first.
    #[serde(skip)]
    pub by_model: Vec<ModelUsage>,
    /// (mtime, size) captured BEFORE the JSONL was mapped. `save_to_cache`
    /// must stamp the cache with this, not a fresh stat: a live session can
    /// be appended between parse and save, and fingerprinting afterwards
    /// would mark stale content as fresh — permanently, if the session then
    /// goes idle.
    #[serde(skip)]
    pub fingerprint: Option<(u64, u64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub timestamp: Option<DateTime<Utc>>,
    pub kind: MessageKind,
    pub content: String,
    pub tokens: Option<TokenUsage>,
    pub tool_name: Option<String>,
    pub model: Option<String>,
    pub message_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum MessageKind {
    User,
    Assistant,
    ToolUse,
    ToolResult,
    Thinking,
    System,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    /// Total cache-creation tokens, both TTLs.
    pub cache_create: u64,
    /// Portion of `cache_create` written at the 1-hour TTL, which bills
    /// at a higher rate. `serde(default)` so a per-session cache blob
    /// written before this field existed still deserializes.
    #[serde(default)]
    pub cache_create_1h: u64,
}

impl From<Tokens> for TokenUsage {
    fn from(t: Tokens) -> Self {
        Self {
            input: t.input,
            output: t.output,
            cache_read: t.cache_read,
            cache_create: t.cache_write,
            cache_create_1h: t.cache_write_1h,
        }
    }
}

impl From<TokenUsage> for Tokens {
    fn from(t: TokenUsage) -> Self {
        Self {
            input: t.input,
            output: t.output,
            cache_read: t.cache_read,
            cache_write: t.cache_create,
            cache_write_1h: t.cache_create_1h,
        }
    }
}

// ── Per-session binary cache (postcard) ──
//
// Two files per session under ~/.claude/ccaudit-cache/<hash>.*:
//   .meta — fingerprint (version + JSONL mtime + JSONL size), how many
//           bytes of `.msgs` are valid, where a parse of the appended
//           lines resumes, and the Session header (no messages, no
//           totals)
//   .msgs — the messages as postcard `Vec<Message>` chunks: the first
//           from a whole-file parse, one more per run that read lines
//           the log gained since
//
// The split exists because cold TUI startup (and `web --no-serve`'s
// projects-list render) only needs the header; reading the messages
// blob for every session just to call `.messages.len()` dominates
// warm runs. The chunks exist because a live session's log can run to
// hundreds of MB: reparsing it and rewriting its `.msgs` on every run
// that saw a few new lines is what they avoid.
//
// `.meta` is the commit point. Writers update `.msgs` first and replace
// `.meta` last, by rename, holding the entry's lock throughout; readers
// take no lock and trust only what `.meta` vouches for.

fn cache_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".claude").join("ccaudit-cache"))
}

/// `(mtime_secs, size)` for `path`, or `None` if it can't be stat'd.
///
/// Public so a provider's transcript parser can capture the fingerprint
/// BEFORE it reads the file — see the `Session::fingerprint` contract.
pub fn file_fingerprint(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    Some((mtime, meta.len()))
}

fn cache_key(path: &Path) -> String {
    format!("{:016x}", crate::source::path_hash(path))
}

// Bump whenever the Session header or Message struct changes shape, the
// on-disk encoding changes, or the parser changes what a Session
// contains — invalidation is fingerprint-based, so a stale blob would
// otherwise stay "fresh" forever.
const CACHE_VERSION: u8 = 3;

/// The head of every `.meta`, whatever its version.
#[derive(Serialize, Deserialize)]
struct CacheMeta {
    version: u8,
    mtime_secs: u64,
    size: u64,
}

/// What follows [`CacheMeta`], ahead of the header.
#[derive(Serialize, Deserialize, Clone)]
struct CacheMetaExt {
    /// `(offset, tail_hash)` of the [`Resume`] the cached parse ended
    /// at, `None` when it ended on a line that may still be mid-write.
    resume: Option<(u64, u64)>,
    /// `(byte_end, msgs_end)` in `.msgs` after each write: the first from
    /// a whole-file parse, one more per extend. The last `byte_end` is
    /// how much of `.msgs` the entry covers — an append that died before
    /// its `.meta` landed leaves bytes past it, which readers ignore and
    /// the next append overwrites.
    segments: Vec<(u64, u32)>,
    /// Changes whenever `.msgs` is rewritten from a whole-file parse,
    /// never on an extend, and is never 0: two reads of one lineage saw
    /// one message list, the earlier a prefix of the later.
    lineage: u64,
}

impl CacheMetaExt {
    fn msgs_len(&self) -> u64 {
        self.segments.last().map_or(0, |&(end, _)| end)
    }
}

/// A lineage for a `.msgs` just rewritten whole.
fn new_lineage() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    (nanos ^ u64::from(std::process::id()).rotate_left(32)) | 1
}

/// One entry's `.meta`, decoded.
struct Entry {
    fingerprint: (u64, u64),
    ext: CacheMetaExt,
    header: Session,
}

fn read_entry(dir: &Path, key: &str) -> Option<Entry> {
    let bytes = fs::read(dir.join(format!("{key}.meta"))).ok()?;
    let (meta, rest): (CacheMeta, &[u8]) = postcard::take_from_bytes(&bytes).ok()?;
    if meta.version != CACHE_VERSION {
        return None;
    }
    let (ext, header) = postcard::from_bytes(rest).ok()?;
    Some(Entry {
        fingerprint: (meta.mtime_secs, meta.size),
        ext,
        header,
    })
}

impl Entry {
    /// The messages, every chunk the entry covers.
    fn messages(&self, dir: &Path, key: &str) -> Option<Vec<Message>> {
        let bytes = fs::read(dir.join(format!("{key}.msgs"))).ok()?;
        // A writer replacing the messages whole retires the `.meta` first,
        // so one still of this lineage means the bytes just read are too.
        if read_entry(dir, key)?.ext.lineage != self.ext.lineage {
            return None;
        }
        decode_msg_chunks(bytes.get(..usize::try_from(self.ext.msgs_len()).ok()?)?)
    }

    /// Messages `start..`, reading `.msgs` from the segment holding
    /// message `start` rather than from the top.
    fn messages_from(&self, dir: &Path, key: &str, start: u32) -> Option<Vec<Message>> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let ext = &self.ext;
        let total = ext.segments.last().map_or(0, |&(_, n)| n);
        if start >= total {
            return (start == total).then(Vec::new);
        }
        let (byte_start, msgs_start) = ext
            .segments
            .iter()
            .take_while(|&&(_, n)| n <= start)
            .last()
            .map_or((0, 0), |&(end, n)| (end, n));
        let mut file = fs::File::open(dir.join(format!("{key}.msgs"))).ok()?;
        let _ = file.seek(SeekFrom::Start(byte_start)).ok()?;
        let mut bytes = vec![0u8; usize::try_from(ext.msgs_len().checked_sub(byte_start)?).ok()?];
        file.read_exact(&mut bytes).ok()?;
        let mut msgs = decode_msg_chunks(&bytes)?;
        let skip = usize::try_from(start - msgs_start).ok()?;
        let _ = msgs.drain(..skip.min(msgs.len()));
        Some(msgs)
    }
}

/// The entry for `path` and the fingerprint it was found fresh against.
fn read_fresh_entry(dir: &Path, key: &str, path: &Path) -> Option<(Entry, (u64, u64))> {
    let current = file_fingerprint(path)?;
    let entry = read_entry(dir, key)?;
    (entry.fingerprint == current).then_some((entry, current))
}

/// Concatenate the postcard `Vec<Message>` chunks in `data`.
fn decode_msg_chunks(data: &[u8]) -> Option<Vec<Message>> {
    let (mut out, mut rest): (Vec<Message>, &[u8]) = postcard::take_from_bytes(data).ok()?;
    while !rest.is_empty() {
        let (chunk, more): (Vec<Message>, &[u8]) = postcard::take_from_bytes(rest).ok()?;
        out.extend(chunk);
        rest = more;
    }
    Some(out)
}

/// Header-only load: the fresh entry's header, messages left empty.
///
/// `fingerprint` is the log's `(mtime, size)` as the caller just scanned
/// it, which saves a `stat` per log.
fn try_load_cached_header(path: &Path, fingerprint: (u64, u64)) -> Option<Session> {
    let dir = cache_dir()?;
    let key = cache_key(path);
    let mut session = read_entry(&dir, &key)
        .filter(|e| e.fingerprint == fingerprint)?
        .header;
    // The header skips this field; fill it from the fingerprint just
    // verified so callers (web generate's incremental stamp) don't have
    // to re-stat.
    session.fingerprint = Some(fingerprint);
    Some(session)
}

/// Read both header and messages from the per-session cache.
///
/// Both come from the same fingerprint slot, so this returns `None` on
/// any miss or mismatch. Used by providers (see
/// `ClaudeCode::parse_session`) to skip the JSONL reparse when the
/// cache is already fresh.
pub fn try_load_cached_full(path: &Path) -> Option<Session> {
    let dir = cache_dir()?;
    let key = cache_key(path);
    let (entry, fingerprint) = read_fresh_entry(&dir, &key, path)?;
    let messages = entry.messages(&dir, &key)?;
    let mut session = entry.header;
    session.messages = messages;
    // The fingerprint this entry was just verified fresh against — also
    // exactly the bytes the cached parse covered (see `resume_at_end`).
    session.fingerprint = Some(fingerprint);
    Some(session)
}

/// Lazy-load the messages blob for `path`. Returns None if the cache
/// is missing or stale; caller falls back to `parse_session`.
pub fn load_messages_for(path: &Path) -> Option<Vec<Message>> {
    load_messages_with_lineage(path).map(|(messages, _)| messages)
}

/// [`load_messages_for`], plus the entry's lineage, for a later [`load_messages_since`] to read only what was
/// added.
pub fn load_messages_with_lineage(path: &Path) -> Option<(Vec<Message>, u64)> {
    let dir = cache_dir()?;
    let key = cache_key(path);
    let (entry, _) = read_fresh_entry(&dir, &key, path)?;
    Some((entry.messages(&dir, &key)?, entry.ext.lineage))
}

/// Messages `start..` of the fresh entry for `path`, if it is still of
/// `lineage`.
///
/// Those are exactly what was added after a read of that lineage that
/// returned the first `start`. `None` otherwise, and always for
/// lineage 0.
pub fn load_messages_since(path: &Path, lineage: u64, start: u32) -> Option<Vec<Message>> {
    if lineage == 0 {
        return None;
    }
    let dir = cache_dir()?;
    let key = cache_key(path);
    let (entry, _) = read_fresh_entry(&dir, &key, path)?;
    if entry.ext.lineage != lineage {
        return None;
    }
    entry.messages_from(&dir, &key, start)
}

/// Load messages for `path` into `session.messages` if not already there.
///
/// Falls back to re-reading the provider's log when the per-session
/// cache is missing or stale; `false` means even that produced nothing.
pub fn ensure_messages_loaded(source: &dyn Source, session: &mut Session, path: &Path) -> bool {
    if !session.messages.is_empty() {
        return true;
    }
    if let Some(msgs) = load_messages_for(path) {
        session.messages = msgs;
        return true;
    }
    if let Some(s) = source.parse_messages(path) {
        session.messages = s.messages;
        return true;
    }
    false
}

/// A writer's exclusive hold on one entry: an OS lock on its `.msgs`,
/// the one file that is updated in place rather than replaced. Released
/// on drop.
struct EntryLock {
    msgs: fs::File,
}

impl EntryLock {
    fn acquire(dir: &Path, key: &str) -> Option<Self> {
        let msgs = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(format!("{key}.msgs")))
            .ok()?;
        msgs.lock().ok()?;
        Some(Self { msgs })
    }

    /// Replace `.msgs` from `at` on with `bytes`.
    fn write_from(&mut self, at: u64, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::{Seek as _, SeekFrom, Write as _};
        self.msgs.set_len(at)?;
        let _ = self.msgs.seek(SeekFrom::Start(at))?;
        self.msgs.write_all(bytes)
    }
}

fn write_meta(
    dir: &Path,
    key: &str,
    fingerprint: (u64, u64),
    ext: &CacheMetaExt,
    header: &Session,
) -> Option<()> {
    let meta = CacheMeta {
        version: CACHE_VERSION,
        mtime_secs: fingerprint.0,
        size: fingerprint.1,
    };
    let bytes = postcard::to_allocvec(&(meta, ext, header)).ok()?;
    crate::fsutil::replace_file(&dir.join(format!("{key}.meta")), &bytes).ok()
}

/// Save a freshly parsed session, with the resume point its parse
/// returned. Best effort: without an entry the next run parses again.
pub fn save_session_to_cache(path: &Path, session: &Session, resume: Option<Resume>) {
    let _ = try_save_to_cache(path, session, resume);
}

fn try_save_to_cache(path: &Path, session: &Session, resume: Option<Resume>) -> Option<()> {
    let dir = cache_dir()?;
    let _ = fs::create_dir_all(&dir);
    let key = cache_key(path);
    // Prefer the fingerprint captured before the parse read the file
    // (see `Session::fingerprint`); a fresh stat here would attribute
    // concurrently-appended bytes to content that predates them.
    let fingerprint = session.fingerprint.or_else(|| file_fingerprint(path))?;
    let msgs = postcard::to_allocvec(&session.messages).ok()?;
    let mut lock = EntryLock::acquire(&dir, &key)?;
    // Another run may have saved this very version while we parsed.
    if read_entry(&dir, &key).is_some_and(|e| e.fingerprint == fingerprint) {
        return Some(());
    }
    // `.msgs` is rewritten in place, so first retire the `.meta` that
    // vouches for its old contents: dying mid-rewrite must leave no
    // entry, not one whose byte count points into the new bytes.
    let _ = fs::remove_file(dir.join(format!("{key}.meta")));
    lock.write_from(0, &msgs).ok()?;
    let ext = CacheMetaExt {
        resume: resume.map(|r| (r.offset, r.tail_hash)),
        segments: vec![(msgs.len() as u64, session.msg_count)],
        lineage: new_lineage(),
    };
    write_meta(&dir, &key, fingerprint, &ext, session)
}

/// Bring a stale per-session entry for `path` up to date from only the
/// lines its log gained, and return the updated header (messages left
/// empty, as [`try_load_cached_header`] returns it).
///
/// The tail's messages go on the end of `.msgs` as one more chunk, and
/// its header fields fold in by the rules a whole-file parse applies
/// (see [`merge_tail`]). `None` when there is nothing to extend — no
/// entry, or one that ended mid-line — when the log no longer
/// extends what the entry parsed, or when `source` can't parse tails;
/// the caller then parses the whole file.
fn try_extend_cached(source: &dyn Source, path: &Path) -> Option<Session> {
    let dir = cache_dir()?;
    let key = cache_key(path);
    // Check before locking: most misses are new logs with no entry.
    let _ = read_entry(&dir, &key)?.ext.resume?;
    let mut lock = EntryLock::acquire(&dir, &key)?;
    let Entry {
        fingerprint: cached,
        mut ext,
        mut header,
    } = read_entry(&dir, &key)?;
    // Before the tail is read, as for a whole-file parse.
    let fingerprint = file_fingerprint(path)?;
    if cached == fingerprint {
        // Another run brought it up to date while we waited for the lock.
        header.fingerprint = Some(fingerprint);
        return Some(header);
    }
    let (offset, tail_hash) = ext.resume?;
    let (tail, resume) = source.parse_messages_tail(path, Resume { offset, tail_hash })?;
    if !tail.messages.is_empty() {
        let chunk = postcard::to_allocvec(&tail.messages).ok()?;
        let at = ext.msgs_len();
        lock.write_from(at, &chunk).ok()?;
        let msgs_end = header.msg_count.saturating_add(tail.msg_count);
        ext.segments.push((at + chunk.len() as u64, msgs_end));
    }
    merge_tail(&mut header, &tail);
    ext.resume = resume.map(|r| (r.offset, r.tail_hash));
    write_meta(&dir, &key, fingerprint, &ext, &header)?;
    header.fingerprint = Some(fingerprint);
    Some(header)
}

/// One file holding every log's header, next to the source's `.db`, so
/// a run whose logs haven't changed reads one file rather than a `.meta`
/// per log. Keyed by path hash; an entry counts only while its
/// fingerprint matches the scan. The per-log entries stay the truth.
#[derive(Deserialize)]
struct HeaderSnapshot {
    version: u8,
    entries: Vec<(u64, (u64, u64), Session)>,
}

/// [`HeaderSnapshot`] by reference, for writing.
#[derive(Serialize)]
struct HeaderSnapshotRef<'a> {
    version: u8,
    entries: Vec<(u64, (u64, u64), &'a Session)>,
}

fn read_header_snapshot(path: &Path) -> FxHashMap<u64, ((u64, u64), Session)> {
    let Some(snapshot) = fs::read(path)
        .ok()
        .and_then(|bytes| postcard::from_bytes::<HeaderSnapshot>(&bytes).ok())
        .filter(|s| s.version == CACHE_VERSION)
    else {
        return FxHashMap::default();
    };
    snapshot
        .entries
        .into_iter()
        .map(|(hash, fingerprint, header)| (hash, (fingerprint, header)))
        .collect()
}

fn write_header_snapshot(path: &Path, files: &[SourceFile], headers: &[Option<Session>]) {
    let entries = files
        .iter()
        .zip(headers)
        .filter_map(|(src, header)| {
            let header = header.as_ref()?;
            Some((src.path_hash, header.fingerprint?, header))
        })
        .collect();
    let snapshot = HeaderSnapshotRef {
        version: CACHE_VERSION,
        entries,
    };
    if let Ok(bytes) = postcard::to_allocvec(&snapshot) {
        let _ = crate::fsutil::replace_file(path, &bytes);
    }
}

/// Fold `tail` — a parse of the lines appended after the ones `head`
/// covers — into `head`'s header, by the rules `SessionBuilder` applies
/// within one file: the first value wins for `started_at`,
/// `first_user_msg`, `model` and `cwd`, the last for `summary`, and
/// counts add.
fn merge_tail(head: &mut Session, tail: &Session) {
    head.started_at = head.started_at.or(tail.started_at);
    if head.first_user_msg.is_none() {
        head.first_user_msg.clone_from(&tail.first_user_msg);
    }
    if head.model.is_none() {
        head.model.clone_from(&tail.model);
    }
    if head.cwd.is_none() {
        head.cwd.clone_from(&tail.cwd);
    }
    if tail.summary.is_some() {
        head.summary.clone_from(&tail.summary);
    }
    head.turn_count += tail.turn_count;
    head.msg_count = head.msg_count.saturating_add(tail.msg_count);
}

// ── JSONL deserialization types ──

// `msg_type` / `subtype` / `timestamp` are matched or parsed and then
// dropped, so they borrow from the line slice (`Cow` still tolerates
// escaped strings, which must allocate). `cwd` and the `RawMessage`
// fields are stored beyond the line's lifetime and stay owned.
#[derive(Deserialize)]
struct RawLine<'a> {
    #[serde(rename = "type", borrow)]
    msg_type: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    subtype: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    timestamp: Option<std::borrow::Cow<'a, str>>,
    message: Option<RawMessage>,
    #[serde(rename = "durationMs")]
    duration_ms: Option<u64>,
    // Claude Code emits the launch-time `cwd` on every user/assistant line.
    // We grab the first non-empty one to recover the unambiguous filesystem
    // path (the parent dir's dash-encoded name loses real hyphens).
    cwd: Option<String>,
}

#[derive(Deserialize)]
struct RawMessage {
    id: Option<String>,
    // Claude Code's `content` is either a string (early user messages)
    // or an array of typed blocks (`text` / `thinking` / `tool_use` /
    // `tool_result`). Modeling that as `RawContent` lets serde do all
    // the field plucking up-front instead of walking a Value at runtime.
    content: Option<RawContent>,
    model: Option<String>,
    usage: Option<RawUsage>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawContent {
    Text(String),
    Blocks(Vec<RawBlock>),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RawBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
    },
    ToolUse {
        name: String,
        // Typed projection of the input fields we actually render. Anything
        // outside this set is skipped at deserialize time, so we never
        // allocate a `serde_json::Value` tree for the input.
        #[serde(default)]
        input: ToolInput,
    },
    ToolResult {
        // Some content arrays nest content as a string; others as an
        // array of `{type:"text", text:"..."}`. Capture either.
        content: Option<RawContent>,
    },
    // Anything we don't model (image blocks today, future kinds) is
    // dropped silently — same behavior as the previous `_ => {}` arm.
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct RawUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    /// Per-TTL split of `cache_creation_input_tokens`. Anthropic bills
    /// the 1-hour tier at 2× input against the 5-minute tier's 1.25×, so
    /// the flat total alone can't be priced. Absent on older logs, where
    /// only the 5-minute tier existed.
    cache_creation: Option<RawCacheCreation>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawCacheCreation {
    ephemeral_1h_input_tokens: u64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ToolInput {
    command: Option<String>,
    description: Option<String>,
    file_path: Option<String>,
    pattern: Option<String>,
}

// ── Parsing helpers ──

fn parse_timestamp(s: &str) -> Option<DateTime<Utc>> {
    // Fast path for "2026-03-30T14:10:41.157Z" format (fixed layout).
    // Gated on a trailing 'Z' so a timestamp carrying a numeric offset
    // ("…+02:00") is NOT misread as UTC — it falls through to chrono's
    // full parser, which honors the offset. Claude Code / Codex always
    // emit the Z form, so the fast path still covers every real line.
    // Any fast-path failure (including shapes chrono accepts but this
    // layout doesn't, e.g. a leap-second ":60") falls through rather
    // than rejecting the line outright.
    fast_parse_timestamp(s.as_bytes()).or_else(|| s.parse::<DateTime<Utc>>().ok())
}

#[allow(clippy::indexing_slicing)] // indices are bounds-checked by b.len() >= 20
fn fast_parse_timestamp(b: &[u8]) -> Option<DateTime<Utc>> {
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b.last() != Some(&b'Z')
    {
        return None;
    }
    let year = i32::try_from(fast_parse_u32(&b[0..4])?).ok()?;
    let month = fast_parse_u32(&b[5..7])?;
    let day = fast_parse_u32(&b[8..10])?;
    let hour = fast_parse_u32(&b[11..13])?;
    let min = fast_parse_u32(&b[14..16])?;
    let sec = fast_parse_u32(&b[17..19])?;
    let ndt = chrono::NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, min, sec)?;
    Some(DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc))
}

fn fast_parse_u32(b: &[u8]) -> Option<u32> {
    let mut n = 0u32;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        n = n * 10 + u32::from(c - b'0');
    }
    Some(n)
}

// Take ownership so the short-string path is a move, not a clone. On the
// truncation path, reuse the buffer (truncate + push_str) instead of
// allocating a new String through `format!`.
fn truncate_str(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s.push_str("...");
    s
}

fn extract_text_content(
    content: RawContent,
    from_user: bool,
) -> Vec<(MessageKind, String, Option<String>)> {
    // Text carries the kind of the line it came from: a `text` block on a
    // `type:"user"` line is the user's prompt (block-array form shows up
    // whenever the prompt has attachments), not assistant output.
    let text_kind = if from_user {
        MessageKind::User
    } else {
        MessageKind::Assistant
    };
    match content {
        RawContent::Text(s) => vec![(text_kind, s, None)],
        RawContent::Blocks(blocks) => {
            let mut out = Vec::with_capacity(blocks.len());
            for b in blocks {
                match b {
                    RawBlock::Text { text } if !text.is_empty() => {
                        out.push((text_kind.clone(), text, None));
                    }
                    RawBlock::Thinking { thinking } if !thinking.is_empty() => {
                        out.push((MessageKind::Thinking, thinking, None));
                    }
                    RawBlock::ToolUse { name, input } => {
                        let input_str = format_tool_input(&name, &input);
                        out.push((MessageKind::ToolUse, input_str, Some(name)));
                    }
                    RawBlock::ToolResult {
                        content: Some(RawContent::Text(text)),
                    } if !text.is_empty() => {
                        out.push((MessageKind::ToolResult, truncate_str(text, 500), None));
                    }
                    RawBlock::ToolResult {
                        content: Some(RawContent::Blocks(inner)),
                    } => {
                        // Tool results occasionally nest `[{type:"text", text:"..."}]`
                        // — pull the first text block, ignore the rest (matches the
                        // pre-typed-deserialize behavior).
                        for ib in inner {
                            if let RawBlock::Text { text } = ib {
                                if !text.is_empty() {
                                    out.push((
                                        MessageKind::ToolResult,
                                        truncate_str(text, 500),
                                        None,
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            out
        }
    }
}

fn format_tool_input(tool: &str, input: &ToolInput) -> String {
    let cmd = input.command.as_deref().unwrap_or("");
    let path = input.file_path.as_deref().unwrap_or("");
    let pat = input.pattern.as_deref().unwrap_or("");
    let desc = input.description.as_deref();
    match tool {
        "Bash" => match desc {
            Some(d) => format!("$ {cmd}\n  # {d}"),
            None => format!("$ {cmd}"),
        },
        "Read" => format!("read {path}"),
        "Write" => format!("write {path}"),
        "Edit" => format!("edit {path}"),
        "Glob" => format!("glob {pat}"),
        "Grep" => format!("grep {pat}"),
        "Agent" => format!("agent: {}", desc.unwrap_or("agent")),
        // Unknown tools: show name only. The previous fallback re-serialized
        // the input as JSON, which required keeping a full `serde_json::Value`
        // around — pricey when 1/3 of all messages are tool_use lines.
        _ => String::new(),
    }
}

// ── Core parser ──

// Parsed data from a single JSONL line, used for parallel intra-file parsing
struct ParsedLine {
    kind: LineParsed,
    timestamp: Option<DateTime<Utc>>,
    cwd: Option<String>,
}

enum LineParsed {
    User {
        parts: Vec<(MessageKind, String, Option<String>)>,
    },
    Assistant {
        parts: Vec<(MessageKind, String, Option<String>)>,
        model: Option<String>,
        tokens: Option<TokenUsage>,
        message_id: Option<String>,
    },
    Summary(String),
    System {
        duration_ms: u64,
    },
}

/// Whether `line` contains `"type":"user"`, `"type":"assistant"`,
/// `"type":"summary"` or `"type":"system"` anywhere — the quick reject in
/// front of [`parse_one_line`]'s full JSON parse.
///
/// One scan for the shared `"type":"` prefix, checking what follows each
/// hit. Searching for the four needles separately reads a line that
/// matches none of them four times over, and most of a large log's bytes
/// sit in exactly those lines (tool output, progress records).
fn has_wanted_type(line: &[u8]) -> bool {
    use std::sync::OnceLock;
    const PREFIX: &[u8] = b"\"type\":\"";
    const KINDS: [&[u8]; 4] = [b"user\"", b"assistant\"", b"summary\"", b"system\""];
    static FINDER: OnceLock<memchr::memmem::Finder<'static>> = OnceLock::new();
    let finder = FINDER.get_or_init(|| memchr::memmem::Finder::new(PREFIX));
    let mut rest = line;
    while let Some(i) = finder.find(rest) {
        let after = rest.get(i + PREFIX.len()..).unwrap_or_default();
        if KINDS.iter().any(|k| after.starts_with(k)) {
            return true;
        }
        // Step one byte, not past the whole prefix: `"type":"` can
        // overlap itself (`"type":"type":"user"`), and the needles
        // matched anywhere, overlaps included.
        rest = rest.get(i + 1..).unwrap_or_default();
    }
    false
}

#[allow(clippy::indexing_slicing)]
fn parse_one_line(line: &[u8]) -> Option<ParsedLine> {
    // Quick reject before paying for full JSON parse. Each needle is the
    // full top-level type field, so nested `"type":"text"` blocks inside
    // assistant content can't false-match.
    if !has_wanted_type(line) {
        return None;
    }

    // JSON parser switch. Default deserializes straight off the immutable
    // mmap'd slice (RawLine's Cow fields borrow from it); with
    // `--features simd-json`, the slice is copied into a mutable buffer
    // that simd-json's SIMD-accelerated parser scribbles in place — the
    // borrows then point into that local buffer, which outlives `raw`.
    #[cfg(feature = "simd-json")]
    let mut simd_buf = line.to_vec();
    #[cfg(feature = "simd-json")]
    let raw: RawLine = simd_json::serde::from_slice(&mut simd_buf).ok()?;
    #[cfg(not(feature = "simd-json"))]
    let raw: RawLine = serde_json::from_slice(line).ok()?;

    let ts = raw.timestamp.as_deref().and_then(parse_timestamp);
    let msg_type = raw.msg_type.as_deref().unwrap_or("");
    let cwd = raw.cwd.filter(|s| !s.is_empty());

    match msg_type {
        "user" => {
            let msg = raw.message?;
            let content = msg.content?;
            let parts = extract_text_content(content, true);
            Some(ParsedLine {
                kind: LineParsed::User { parts },
                timestamp: ts,
                cwd,
            })
        }
        "assistant" => {
            let msg = raw.message?;
            let content = msg.content?;
            let parts = extract_text_content(content, false);
            let tokens = msg.usage.as_ref().map(|u| TokenUsage {
                input: u.input_tokens.unwrap_or(0),
                output: u.output_tokens.unwrap_or(0),
                cache_read: u.cache_read_input_tokens.unwrap_or(0),
                cache_create: u.cache_creation_input_tokens.unwrap_or(0),
                cache_create_1h: u
                    .cache_creation
                    .as_ref()
                    .map_or(0, |c| c.ephemeral_1h_input_tokens),
            });
            Some(ParsedLine {
                kind: LineParsed::Assistant {
                    parts,
                    model: msg.model,
                    tokens,
                    message_id: msg.id,
                },
                timestamp: ts,
                cwd,
            })
        }
        "summary" => {
            let msg = raw.message?;
            let text = match msg.content? {
                RawContent::Text(s) => s,
                RawContent::Blocks(blocks) => blocks.into_iter().find_map(|b| match b {
                    RawBlock::Text { text } => Some(text),
                    _ => None,
                })?,
            };
            Some(ParsedLine {
                kind: LineParsed::Summary(text),
                timestamp: ts,
                cwd,
            })
        }
        "system" => {
            if raw.subtype.as_deref() == Some("turn_duration") {
                raw.duration_ms.map(|dur| ParsedLine {
                    kind: LineParsed::System { duration_ms: dur },
                    timestamp: ts,
                    cwd,
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

// Accumulator for the line-merge loop. Carved out so both the
// sequential (fused) and parallel (collect-then-merge) paths in
// `parse_session` share the same logic.
struct SessionBuilder {
    messages: Vec<Message>,
    summary: Option<String>,
    first_user_msg: Option<String>,
    model: Option<String>,
    turn_count: usize,
    cwd: Option<String>,
}

impl SessionBuilder {
    fn with_capacity(line_estimate: usize) -> Self {
        Self {
            // ~1.3 messages per line for typical Claude logs (assistant
            // lines fan out into text+tool blocks); overshooting by 30%
            // is cheaper than reallocating mid-loop.
            messages: Vec::with_capacity(line_estimate * 13 / 10),
            summary: None,
            first_user_msg: None,
            model: None,
            turn_count: 0,
            cwd: None,
        }
    }

    fn push(&mut self, parsed: ParsedLine) {
        let ts = parsed.timestamp;
        if self.cwd.is_none() {
            self.cwd = parsed.cwd;
        }
        match parsed.kind {
            LineParsed::User { parts } => {
                // A "user" line whose parts are all tool_results is the
                // harness returning tool output, not a human turn.
                let mut is_human_turn = false;
                for (kind, text, tool_name) in parts {
                    if kind == MessageKind::User {
                        is_human_turn = true;
                        if self.first_user_msg.is_none() {
                            // Slice-truncate so a 50KB paste doesn't get
                            // cloned just to throw away 49.8KB of it.
                            self.first_user_msg = Some(truncated_copy(&text, 200));
                        }
                    }
                    if kind == MessageKind::ToolResult && text.is_empty() {
                        continue;
                    }
                    self.messages.push(Message {
                        timestamp: ts,
                        kind,
                        content: text,
                        tokens: None,
                        tool_name,
                        model: None,
                        message_id: None,
                    });
                }
                if is_human_turn {
                    self.turn_count += 1;
                }
            }
            LineParsed::Assistant {
                parts,
                model: mut msg_model,
                tokens,
                mut message_id,
            } => {
                if self.model.is_none() {
                    self.model.clone_from(&msg_model);
                }
                // Keep tool_use parts even when their rendered input is
                // empty (unmodeled tools) — dropping them drops the
                // line's token usage from the reports entirely.
                // Id-less lines get usage on the FIRST part only, since
                // downstream dedup can't coalesce parts without an id.
                let mut usage_left = tokens;
                let mut iter = parts
                    .into_iter()
                    .filter(|(k, t, _)| *k == MessageKind::ToolUse || !t.is_empty())
                    .peekable();
                // Peek-ahead trick: clone msg_model / message_id for
                // every part except the last, where we move. For the
                // typical single-part assistant line this lands on
                // `is_last` immediately and skips all string clones.
                let mut pushed_any = false;
                while let Some((kind, text, tool_name)) = iter.next() {
                    pushed_any = true;
                    let is_last = iter.peek().is_none();
                    let (m, mid) = if is_last {
                        (msg_model.take(), message_id.take())
                    } else {
                        (msg_model.clone(), message_id.clone())
                    };
                    let part_tokens = if mid.is_some() {
                        tokens
                    } else {
                        usage_left.take()
                    };
                    self.messages.push(Message {
                        timestamp: ts,
                        kind,
                        content: text,
                        tokens: part_tokens,
                        tool_name,
                        model: m,
                        message_id: mid,
                    });
                }
                // A line whose blocks are all unmodeled (redacted_thinking,
                // image-only, server tools) still bills tokens — record an
                // empty placeholder so the usage still reaches the reports.
                if !pushed_any && tokens.is_some() {
                    self.messages.push(Message {
                        timestamp: ts,
                        kind: MessageKind::Assistant,
                        content: String::new(),
                        tokens,
                        tool_name: None,
                        model: msg_model.take(),
                        message_id: message_id.take(),
                    });
                }
            }
            LineParsed::Summary(text) => {
                self.summary = Some(text);
            }
            LineParsed::System { duration_ms } => {
                self.messages.push(Message {
                    timestamp: ts,
                    kind: MessageKind::System,
                    content: format!("Turn completed in {:.1}s", duration_ms as f64 / 1000.0),
                    tokens: None,
                    tool_name: None,
                    model: None,
                    message_id: None,
                });
            }
        }
    }
}

// Slice-truncate a String into a fresh, short owned copy. Avoids
// cloning the whole input when we know the keeper portion is small.
pub(crate) fn truncated_copy(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + 3);
    out.push_str(&s[..end]);
    out.push_str("...");
    out
}

/// Parse a whole log. A readable one with nothing in it is an empty
/// `Session`, not `None` — see the [`Source::parse_session`] contract.
pub fn parse_session(path: &Path) -> Option<Session> {
    parse_session_resumable(path).map(|(s, _)| s)
}

/// [`parse_session`], plus where an append can resume (see
/// [`parse_session_tail`]).
///
/// The resume point is `None` when the file is empty or ends in a line
/// that parsed without its newline — one a later append might still be
/// completing.
pub fn parse_session_resumable(path: &Path) -> Option<(Session, Option<Resume>)> {
    // Fingerprint BEFORE opening: an append racing the parse must leave
    // the cache entry stale (old fingerprint, old content), never stamp
    // the new (mtime,size) onto content that predates it.
    let fingerprint = file_fingerprint(path)?;
    if fingerprint.1 == 0 {
        return Some((
            build_session(path, SessionBuilder::with_capacity(0), Some(fingerprint)),
            None,
        ));
    }
    let file = fs::File::open(path).ok()?;
    // Read up to the length now, which bytes appended since the
    // fingerprint may extend; the resume offset records how far it got.
    let len = file.metadata().ok()?.len();
    let mut b = SessionBuilder::with_capacity(line_estimate(len));
    let resume = resume_after(&file, parse_file_range(&file, 0, len, &mut b)?);
    Some((build_session(path, b, Some(fingerprint)), resume))
}

/// Parse only what was appended to `path` since `prev`, a resume point
/// from [`parse_session_resumable`] or an earlier tail parse.
///
/// `None` when the file no longer extends that parse: it's shorter than
/// the offset, or the [`crate::source::RESUME_WINDOW`] bytes before it
/// changed. The returned `Session` covers the tail alone and carries no
/// fingerprint.
pub fn parse_session_tail(path: &Path, prev: Resume) -> Option<(Session, Option<Resume>)> {
    if prev.offset == 0 {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len < prev.offset || window_hash_at(&file, prev.offset)? != prev.tail_hash {
        return None;
    }
    let mut b = SessionBuilder::with_capacity(line_estimate(len - prev.offset));
    let resume = resume_after(&file, parse_file_range(&file, prev.offset, len, &mut b)?);
    Some((build_session(path, b, None), resume))
}

/// The resume point for a session loaded from a per-session cache entry
/// that is fresh at `size` bytes: `size` itself, when the file ends in a
/// newline.
///
/// A fresh entry means the cached parse read exactly `size` bytes — its
/// fingerprint was taken before the file was opened, and the file can
/// only have grown since. Reads just the last
/// [`crate::source::RESUME_WINDOW`] bytes.
pub fn resume_at_end(path: &Path, size: u64) -> Option<Resume> {
    let file = fs::File::open(path).ok()?;
    let mut last = [0u8; 1];
    read_at(&file, &mut last, size.checked_sub(1)?).ok()?;
    if last != *b"\n" {
        return None;
    }
    Some(Resume {
        offset: size,
        tail_hash: window_hash_at(&file, size)?,
    })
}

/// Lines of about 600 bytes, the typical Claude Code record — enough to
/// size the builder's buffers without growing them mid-parse.
fn line_estimate(bytes: u64) -> usize {
    usize::try_from(bytes / 600).unwrap_or(usize::MAX)
}

/// Fill `buf` from `file` at `offset`, without moving a shared cursor,
/// so threads can read one file's chunks at once.
#[cfg(unix)]
fn read_at(file: &fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    file.read_exact_at(buf, offset)
}

#[cfg(not(unix))]
fn read_at(file: &fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt as _;
    let mut done = 0;
    while let Some(rest) = buf.get_mut(done..).filter(|r| !r.is_empty()) {
        match file.seek_read(rest, offset + done as u64) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// `fnv1a` of the [`crate::source::RESUME_WINDOW`] bytes of `file` ending
/// at `offset`. `None` when `offset` is past the end.
fn window_hash_at(file: &fs::File, offset: u64) -> Option<u64> {
    let lo = offset.saturating_sub(crate::source::RESUME_WINDOW);
    let mut buf = vec![0u8; usize::try_from(offset - lo).ok()?];
    read_at(file, &mut buf, lo).ok()?;
    Some(crate::source::fnv1a(&buf))
}

/// Ranges larger than this are parsed by [`parse_large_range`].
const PAR_PARSE_MIN: u64 = 10_000_000;

/// Target chunk size for [`parse_large_range`]: large enough that
/// per-chunk overhead vanishes, small enough that a multi-GB log splits
/// into hundreds of pieces and keeps every core busy to the end.
const PARSE_CHUNK: u64 = 4 << 20;

/// Where a parse of part of a log stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    /// Just past the last `\n` it read: where a parse of the bytes
    /// appended later picks up.
    At(u64),
    /// On an unterminated final line that parsed, which no offset can
    /// resume after (see [`parse_lines`]).
    MidLine,
}

/// Where a later tail parse resumes after a parse that ended at `stop`.
fn resume_after(file: &fs::File, stop: Stop) -> Option<Resume> {
    let Stop::At(offset) = stop else {
        return None;
    };
    Some(Resume {
        offset,
        tail_hash: window_hash_at(file, offset)?,
    })
}

/// Parse `file[start..end]` into `b`; `start` is 0 or a line start.
/// `None` on a read error.
fn parse_file_range(file: &fs::File, start: u64, end: u64, b: &mut SessionBuilder) -> Option<Stop> {
    parse_file_range_with(file, start, end, b, PAR_PARSE_MIN, PARSE_CHUNK)
}

/// [`parse_file_range`] with the size thresholds as parameters, so tests
/// can drive the chunked path over a small file.
fn parse_file_range_with(
    file: &fs::File,
    start: u64,
    end: u64,
    b: &mut SessionBuilder,
    par_min: u64,
    chunk: u64,
) -> Option<Stop> {
    // Strip a UTF-8 BOM (files round-tripped through editors add one) so
    // the first line's JSON parse doesn't silently fail.
    let mut bom = [0u8; 3];
    let start = if start == 0 && end >= 3 && read_at(file, &mut bom, 0).is_ok() && bom == *BOM {
        3
    } else {
        start
    };
    let len = end.checked_sub(start)?;
    if len > par_min {
        return parse_large_range(file, start, end, chunk, b);
    }
    let mut buf = vec![0u8; usize::try_from(len).ok()?];
    read_at(file, &mut buf, start).ok()?;
    Some(parse_lines(&buf, b).map_or(Stop::MidLine, |rel| Stop::At(start + rel as u64)))
}

const BOM: &[u8; 3] = b"\xEF\xBB\xBF";

/// Call `f` with each non-empty line of `body`, without its `\n`.
#[allow(clippy::indexing_slicing)] // start ≤ pos < body.len(), both from memchr
fn for_each_line(body: &[u8], mut f: impl FnMut(&[u8])) {
    let mut start = 0;
    for pos in memchr::memchr_iter(b'\n', body) {
        if pos > start {
            f(&body[start..pos]);
        }
        start = pos + 1;
    }
}

/// [`parse_lines`] for a range too large to read in one piece: cut into
/// line-aligned chunks of about `chunk` bytes that are read and parsed
/// in parallel, then merged in file order, since order matters for
/// `first_user_msg` / `model`.
///
/// Positional reads, not a memory map: page faults are what a mapped
/// multi-GB log spends its parse on — 6 s of system time for 4.9 GB,
/// against 0.4 s to `read` the same bytes.
fn parse_large_range(
    file: &fs::File,
    start: u64,
    end: u64,
    chunk: u64,
    b: &mut SessionBuilder,
) -> Option<Stop> {
    let complete = last_line_end(file, start, end)?;
    let bounds = line_aligned_chunks(file, start, complete, chunk)?;
    let parsed: Vec<Vec<ParsedLine>> = bounds
        .par_iter()
        .map(|&(s, e)| {
            let mut buf = vec![0u8; usize::try_from(e - s).ok()?];
            read_at(file, &mut buf, s).ok()?;
            let mut out = Vec::with_capacity(buf.len() / 600);
            for_each_line(&buf, |line| {
                if let Some(p) = parse_one_line(line) {
                    out.push(p);
                }
            });
            Some(out)
        })
        .collect::<Option<_>>()?;
    for p in parsed.into_iter().flatten() {
        b.push(p);
    }
    let mut rest = vec![0u8; usize::try_from(end - complete).ok()?];
    read_at(file, &mut rest, complete).ok()?;
    if !rest.is_empty() {
        if let Some(p) = parse_one_line(&rest) {
            b.push(p);
            return Some(Stop::MidLine);
        }
    }
    Some(Stop::At(complete))
}

/// Scan granularity for the newline searches that place chunk bounds.
const PROBE: usize = 64 << 10;

/// The offset just past the last `\n` in `file[start..end]`, or `start`
/// when there is none.
fn last_line_end(file: &fs::File, start: u64, end: u64) -> Option<u64> {
    let mut buf = vec![0u8; PROBE];
    let mut hi = end;
    while hi > start {
        let lo = hi.saturating_sub(PROBE as u64).max(start);
        let block = buf.get_mut(..usize::try_from(hi - lo).ok()?)?;
        read_at(file, block, lo).ok()?;
        if let Some(i) = memchr::memrchr(b'\n', block) {
            return Some(lo + i as u64 + 1);
        }
        hi = lo;
    }
    Some(start)
}

/// `(start, end)` ranges covering `file[start..end]` — which is empty or
/// ends in `\n` — each ending just past a `\n` and at least `target`
/// bytes long except the last.
fn line_aligned_chunks(
    file: &fs::File,
    start: u64,
    end: u64,
    target: u64,
) -> Option<Vec<(u64, u64)>> {
    let mut buf = vec![0u8; PROBE];
    let mut out = Vec::new();
    let mut s = start;
    while s < end {
        let mut probe = s.saturating_add(target.max(1));
        let mut e = end;
        while probe < end {
            let block = buf.get_mut(..usize::try_from((end - probe).min(PROBE as u64)).ok()?)?;
            read_at(file, block, probe).ok()?;
            if let Some(i) = memchr::memchr(b'\n', block) {
                e = probe + i as u64 + 1;
                break;
            }
            probe += block.len() as u64;
        }
        out.push((s, e));
        s = e;
    }
    Some(out)
}

/// Parse every line of `data` into `b`.
///
/// Returns the offset just past the last `\n` — where a later append
/// resumes — or `None` when an unterminated final line parsed. Bytes
/// appended next join that line in a whole-file parse, so no offset
/// reproduces it: resuming after it keeps the line even if the joined
/// one wouldn't parse, and resuming before it counts it twice. An
/// unterminated line that *doesn't* parse contributed nothing, so
/// resuming before it is exact.
fn parse_lines(data: &[u8], b: &mut SessionBuilder) -> Option<usize> {
    let complete = memchr::memrchr(b'\n', data).map_or(0, |i| i + 1);
    let (body, unterminated) = data.split_at(complete);
    for_each_line(body, |line| {
        if let Some(p) = parse_one_line(line) {
            b.push(p);
        }
    });
    if !unterminated.is_empty() {
        if let Some(p) = parse_one_line(unterminated) {
            b.push(p);
            return None;
        }
    }
    Some(complete)
}

fn build_session(path: &Path, b: SessionBuilder, fingerprint: Option<(u64, u64)>) -> Session {
    Session {
        id: path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_owned(),
        file_path: path.to_path_buf(),
        started_at: b.messages.iter().find_map(|m| m.timestamp),
        msg_count: u32::try_from(b.messages.len()).unwrap_or(u32::MAX),
        messages: b.messages,
        summary: b.summary,
        first_user_msg: b.first_user_msg,
        cwd: b.cwd,
        turn_count: b.turn_count,
        model: b.model,
        fingerprint,
        ..Session::default()
    }
}

// ── Sessions by project (TUI and web) ──

/// Every session of `source`, grouped by project, with headers and usage
/// but no messages; [`ensure_messages_loaded`] fetches those.
pub fn load_all_projects(source: &dyn Source) -> Vec<Project> {
    load_projects(source, &mut crate::cache::load(source))
}

/// [`load_all_projects`] from a cache already loaded. Projects and usage
/// are the cache's own, so they are the ones the reports show. With
/// `CCAUDIT_PROF`, says on stderr how many headers were cached.
pub fn load_projects(source: &dyn Source, cache: &mut crate::cache::LoadedCache) -> Vec<Project> {
    let files = cache.files(source).to_vec();
    let headers = load_headers(source, &files);
    let row_of: FxHashMap<u64, usize> = cache
        .sessions()
        .iter()
        .enumerate()
        .map(|(row, s)| (s.path_hash, row))
        .collect();

    let mut by_project: Vec<Vec<Session>> = vec![Vec::new(); cache.projects.len()];
    for (header, file) in headers.into_iter().zip(files) {
        // A log with no messages has nothing to show.
        let Some(mut session) = header.filter(|h| h.msg_count > 0) else {
            continue;
        };
        let Some(&row) = row_of.get(&file.path_hash) else {
            continue;
        };
        session.file_path = file.path;
        session.by_model = cache.session_usage(row, source);
        for m in &session.by_model {
            session.usage += m.usage;
        }
        if session.usage.calls > 0 {
            session.ended_at = DateTime::from_timestamp(session.usage.last_ts, 0);
        }
        let project = cache.sessions().get(row).map(|s| usize::from(s.project_id));
        if let Some(sessions) = project.and_then(|p| by_project.get_mut(p)) {
            sessions.push(session);
        }
    }

    let mut projects: Vec<Project> = cache
        .projects
        .iter()
        .zip(by_project)
        .filter(|(_, sessions)| !sessions.is_empty())
        .map(|(name, sessions)| Project::new(name.clone(), sessions))
        .collect();
    projects.sort_by_key(|p| std::cmp::Reverse(p.last_active));
    projects
}

impl Project {
    fn new(name: String, mut sessions: Vec<Session>) -> Self {
        sessions.sort_by_key(|s| std::cmp::Reverse(s.started_at));
        let duration_ms = |s: &Session| {
            let ms = (s.ended_at? - s.started_at?).num_milliseconds();
            u64::try_from(ms).ok()
        };
        Self {
            name,
            total_tokens: sessions.iter().map(|s| s.usage.tokens.total()).sum(),
            last_active: sessions.iter().filter_map(|s| s.ended_at).max(),
            total_msgs: sessions.iter().map(|s| u64::from(s.msg_count)).sum(),
            total_dur_ms: sessions.iter().filter_map(duration_ms).sum(),
            total_cost: sessions.iter().map(|s| s.usage.cost.total()).sum(),
            sessions,
        }
    }
}

/// Each log's header, without its messages.
#[allow(clippy::print_stderr)]
fn load_headers(source: &dyn Source, files: &[SourceFile]) -> Vec<Option<Session>> {
    // First the cheap paths: the header snapshot, a fresh entry's
    // header, then an entry extended by the lines its log gained. What's
    // left needs a whole parse, which the next step announces when it's
    // large. Snapshot headers are moved out first, so the parallel pass
    // owns them.
    let snapshot_path = source.cache_path().map(|p| p.with_extension("headers"));
    let mut snapshot = snapshot_path
        .as_deref()
        .map(read_header_snapshot)
        .unwrap_or_default();
    let snapshot_len = snapshot.len();
    let from_snapshot: Vec<Option<((u64, u64), Session)>> = files
        .iter()
        .map(|src| {
            snapshot
                .remove(&src.path_hash)
                .filter(|(fp, _)| *fp == (src.mtime, src.size))
        })
        .collect();
    drop(snapshot);
    let snapshot_hits = AtomicUsize::new(0);
    let hits = AtomicUsize::new(0);
    let extended = AtomicUsize::new(0);
    // Nearly every step is `Ready`, so boxing it would add an allocation
    // per log to shrink only the rare `Whole`.
    #[allow(clippy::large_enum_variant)]
    enum Step {
        Ready(Session),
        Whole,
    }
    let steps: Vec<Step> = files
        .par_iter()
        .zip(from_snapshot.into_par_iter())
        .map(|(src, snap)| {
            if let Some((fingerprint, mut session)) = snap {
                session.fingerprint = Some(fingerprint);
                let _ = snapshot_hits.fetch_add(1, Ordering::Relaxed);
                return Step::Ready(session);
            }
            if let Some(session) = try_load_cached_header(&src.path, (src.mtime, src.size)) {
                let _ = hits.fetch_add(1, Ordering::Relaxed);
                return Step::Ready(session);
            }
            if let Some(session) = try_extend_cached(source, &src.path) {
                let _ = extended.fetch_add(1, Ordering::Relaxed);
                return Step::Ready(session);
            }
            Step::Whole
        })
        .collect();

    let (whole, whole_bytes) = steps
        .iter()
        .zip(files)
        .filter(|(step, _)| matches!(step, Step::Whole))
        .fold((0, 0), |(n, bytes), (_, src)| (n + 1, bytes + src.size));
    crate::cache::announce_indexing(whole, whole_bytes);

    let headers: Vec<Option<Session>> = steps
        .into_par_iter()
        .zip(files.par_iter())
        .map(|(step, src)| match step {
            Step::Ready(session) => Some(session),
            Step::Whole => {
                // Save before dropping the messages, so the next run
                // takes one of the cheap paths above.
                let (mut session, resume) = source.parse_messages_resumable(&src.path)?;
                save_session_to_cache(&src.path, &session, resume);
                session.messages = Vec::new();
                Some(session)
            }
        })
        .collect();

    // Rewrite the snapshot when it no longer matches: a log changed,
    // appeared, or went away.
    let snapshot_hits = snapshot_hits.load(Ordering::Relaxed);
    if snapshot_hits != files.len() || snapshot_len != files.len() {
        if let Some(path) = snapshot_path.as_deref() {
            write_header_snapshot(path, files, &headers);
        }
    }

    if std::env::var_os("CCAUDIT_PROF").is_some() {
        let hits = snapshot_hits + hits.load(Ordering::Relaxed);
        let extended = extended.load(Ordering::Relaxed);
        eprintln!(
            "cache: {hits} hits, {extended} extended, {whole} parsed whole ({} MB)",
            whole_bytes >> 20
        );
    }
    headers
}

impl Session {
    /// Canonical display-name fallback chain: summary > first user
    /// message > session id. Any caller that needs the user-visible
    /// title for a session goes through this — keeps the TUI list,
    /// the web sidebar, and the cache's stored `display_name` aligned.
    pub fn display_name(&self) -> &str {
        if let Some(ref s) = self.summary {
            s.as_str()
        } else if let Some(ref m) = self.first_user_msg {
            m.as_str()
        } else {
            &self.id
        }
    }
}

impl std::fmt::Display for MessageKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MessageKind::User => write!(f, "USER"),
            MessageKind::Assistant => write!(f, "ASST"),
            MessageKind::ToolUse => write!(f, "TOOL"),
            MessageKind::ToolResult => write!(f, "RSLT"),
            MessageKind::Thinking => write!(f, "THNK"),
            MessageKind::System => write!(f, "SYS"),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn user(text: &str, ts: &str) -> String {
        serde_json::json!({
            "type": "user",
            "cwd": "/work/demo",
            "timestamp": ts,
            "message": { "role": "user", "content": text }
        })
        .to_string()
    }

    fn assistant(id: &str, model: &str, ts: &str, output: u64, text: &str) -> String {
        serde_json::json!({
            "type": "assistant",
            "timestamp": ts,
            "message": {
                "id": id,
                "role": "assistant",
                "model": model,
                "content": [{ "type": "text", "text": text }],
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": output,
                    "cache_read_input_tokens": 5,
                    "cache_creation_input_tokens": 1
                }
            }
        })
        .to_string()
    }

    fn summary(text: &str) -> String {
        serde_json::json!({ "type": "summary", "message": { "content": text } }).to_string()
    }

    /// A log with what the line merge depends on: a summary a later one
    /// replaces, a first user message, a streamed assistant message split
    /// across lines, a skipped record that quotes `"type":"user"` inside
    /// it, lines longer than the small chunk sizes below, a turn
    /// duration, and a blank line.
    fn sample_lines() -> Vec<String> {
        let long = "x".repeat(5000);
        vec![
            summary("first title"),
            user("hello there", "2026-04-01T12:00:00.000Z"),
            assistant(
                "msg_1",
                "claude-opus-4-7",
                "2026-04-01T12:00:01.000Z",
                3,
                "part one",
            ),
            assistant(
                "msg_1",
                "claude-opus-4-7",
                "2026-04-01T12:00:01.500Z",
                9,
                "part two",
            ),
            serde_json::json!({ "type": "progress", "data": { "text": "\"type\":\"user\"" } })
                .to_string(),
            String::new(),
            user(&long, "2026-04-01T12:01:00.000Z"),
            assistant(
                "msg_2",
                "claude-sonnet-4-6",
                "2026-04-01T12:01:02.000Z",
                40,
                &long,
            ),
            serde_json::json!({
                "type": "system",
                "subtype": "turn_duration",
                "durationMs": 1500,
                "timestamp": "2026-04-01T12:01:03.000Z"
            })
            .to_string(),
            summary("final title"),
            user("bye", "2026-04-01T12:02:00.000Z"),
        ]
    }

    fn write_log(bytes: &[u8]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
        f
    }

    fn joined(lines: &[String]) -> String {
        let mut out = String::new();
        for line in lines {
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    /// Everything a parse produced that a cache or a renderer keeps.
    fn shape(s: &Session) -> String {
        format!(
            "{:?} {:?} {:?} {} {:?} {} {:?} {:?}",
            s.summary,
            s.first_user_msg,
            s.started_at,
            s.turn_count,
            s.model,
            s.msg_count,
            s.cwd,
            s.messages
        )
    }

    fn parse_range(path: &Path, start: u64, par_min: u64, chunk: u64) -> (Session, Option<Stop>) {
        let file = fs::File::open(path).unwrap();
        let end = file.metadata().unwrap().len();
        let mut b = SessionBuilder::with_capacity(0);
        let stop = parse_file_range_with(&file, start, end, &mut b, par_min, chunk);
        (build_session(path, b, None), stop)
    }

    #[test]
    fn type_check_matches_any_of_the_four_needles() {
        let needles: [&[u8]; 4] = [
            b"\"type\":\"user\"",
            b"\"type\":\"assistant\"",
            b"\"type\":\"summary\"",
            b"\"type\":\"system\"",
        ];
        let cases: [&[u8]; 9] = [
            b"",
            br#"{"type":"user","x":1}"#,
            br#"{"a":{"type":"text"},"type":"assistant"}"#,
            br#"{"type":"progress","data":"{\"type\":\"user\"}"}"#,
            br#"{"type":"progress","nested":{"type":"system"}}"#,
            br#"{"type":"type":"user"}"#,
            br#"{"type":"users"}"#,
            br#"{"type":"summary"#,
            br#"{"type":"summary"}"#,
        ];
        for line in cases {
            let naive = needles
                .iter()
                .any(|n| memchr::memmem::find(line, n).is_some());
            assert_eq!(
                has_wanted_type(line),
                naive,
                "{}",
                String::from_utf8_lossy(line)
            );
        }
    }

    #[test]
    fn chunked_parse_matches_the_single_pass() {
        let mut body = b"\xEF\xBB\xBF".to_vec();
        body.extend(joined(&sample_lines()).bytes());
        let complete = body.len() as u64;
        // As written, then cut mid-line (a partial line that won't
        // parse), then ending on a whole line with no newline yet.
        let last = user("no newline yet", "2026-04-01T12:03:00.000Z");
        let variants = [
            body.clone(),
            [body.as_slice(), &last.as_bytes()[..20]].concat(),
            [body.as_slice(), last.as_bytes()].concat(),
        ];
        for bytes in &variants {
            let log = write_log(bytes);
            let (want, want_stop) = parse_range(log.path(), 0, u64::MAX, PARSE_CHUNK);
            assert!(want.msg_count > 0);
            for chunk in [1, 7, 100, 4096, 1 << 20] {
                let (got, got_stop) = parse_range(log.path(), 0, 0, chunk);
                assert_eq!(shape(&got), shape(&want), "chunk {chunk}");
                assert_eq!(got_stop, want_stop, "chunk {chunk}");
            }
        }
        let stops: Vec<_> = variants
            .iter()
            .map(|bytes| parse_range(write_log(bytes).path(), 0, u64::MAX, PARSE_CHUNK).1)
            .collect();
        assert_eq!(
            stops,
            [
                Some(Stop::At(complete)),
                Some(Stop::At(complete)),
                Some(Stop::MidLine)
            ]
        );
    }

    #[test]
    fn tail_parses_fold_into_the_whole_file_parse() {
        let lines = sample_lines();
        for split in 1..lines.len() {
            let log = write_log(joined(&lines[..split]).as_bytes());
            let (mut head, resume) = parse_session_resumable(log.path()).unwrap();
            let resume = resume.expect("a whole-line prefix resumes");

            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(log.path())
                .unwrap();
            f.write_all(joined(&lines[split..]).as_bytes()).unwrap();
            drop(f);

            let (tail, tail_resume) = parse_session_tail(log.path(), resume).unwrap();
            merge_tail(&mut head, &tail);
            head.messages.extend(tail.messages);
            let (whole, whole_resume) = parse_session_resumable(log.path()).unwrap();
            assert_eq!(shape(&head), shape(&whole), "split after line {split}");
            assert_eq!(tail_resume, whole_resume, "split after line {split}");
        }
    }

    #[test]
    fn tail_parse_refuses_a_rewritten_prefix() {
        let lines = sample_lines();
        let log = write_log(joined(&lines[..3]).as_bytes());
        let (_, resume) = parse_session_resumable(log.path()).unwrap();
        let mut rewritten = joined(&lines[..3]).into_bytes();
        rewritten[2] ^= 1;
        rewritten.extend(joined(&lines[3..]).bytes());
        fs::write(log.path(), rewritten).unwrap();
        assert!(parse_session_tail(log.path(), resume.unwrap()).is_none());
    }

    #[test]
    fn message_chunks_decode_in_order() {
        let log = write_log(joined(&sample_lines()).as_bytes());
        let (s, _) = parse_session_resumable(log.path()).unwrap();
        let (a, b) = s.messages.split_at(3);
        let mut bytes = postcard::to_allocvec(&a.to_vec()).unwrap();
        bytes.extend(postcard::to_allocvec(&b.to_vec()).unwrap());
        let decoded = decode_msg_chunks(&bytes).unwrap();
        assert_eq!(format!("{decoded:?}"), format!("{:?}", s.messages));

        bytes.push(0xFF);
        assert!(decode_msg_chunks(&bytes).is_none(), "trailing junk");
    }
}

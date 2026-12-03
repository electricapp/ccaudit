use crate::cache::LoadedCache;
use crate::parse::{self, MessageKind, Project};
use crate::source::{day_to_date, path_hash};
use crate::style;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

// What the web app actually consumes per project: just the name
// (display + filter key) and the session list. Per-project totals
// (tokens, cost, msg_count, last_active) are recomputed in JS from
// sessions at render time so date / model filters can shrink them
// — shipping pre-aggregated copies would lie under any active filter.
#[derive(Serialize)]
struct IndexProject<'a> {
    name: &'a str,
    sessions: Vec<IndexSession<'a>>,
}

#[derive(Serialize)]
struct IndexSession<'a> {
    id: &'a str,
    /// Conversation id `claude -r` can actually resume — a subagent
    /// transcript resumes its parent, not itself.
    resume_id: String,
    /// Session's recorded working directory. `claude -r` resolves against
    /// the project derived from the shell's cwd, so the copied command has
    /// to `cd` there first or it won't find the conversation.
    cwd: Option<&'a str>,
    summary: Option<&'a str>,
    first_user_msg: Option<&'a str>,
    total_input_tokens: u64,
    total_output_tokens: u64,
    total_cache_read: u64,
    total_cache_create: u64,
    // Pre-rendered rfc3339 strings — chrono can't hand out a borrowed
    // representation, so these necessarily allocate. Kept owned.
    started_at: Option<String>,
    ended_at: Option<String>,
    turn_count: usize,
    model: Option<&'a str>,
    msg_count: usize,
    cost: f64,
    // Per-token-type dollar costs. Sum to `cost`. Shipped so the
    // web's cost-cell hover can show the real breakdown without
    // re-pricing on the JS side.
    cost_input: f64,
    cost_output: f64,
    cost_cache_read: f64,
    cost_cache_create: f64,
    file: &'a str,
    /// Per-hour token aggregates, each: `[unix_hour_ts, in, out, cr, cw]`.
    /// Built from real per-message timestamps so the hour histogram
    /// doesn't have to guess where within a session the tokens landed.
    /// Compact array-of-arrays to keep JSON small.
    hourly: &'a [[u64; 5]],
    /// Count of `ToolUse` invocations by `tool_name`, aggregated across
    /// this session. Powers the dashboard pie chart's `by tool` mode.
    /// Small map — each session touches maybe 5–20 distinct tools.
    tool_counts: &'a FxHashMap<String, u32>,
}

fn build_tool_counts_from(messages: &[parse::Message]) -> FxHashMap<String, u32> {
    let mut map: FxHashMap<String, u32> =
        FxHashMap::with_capacity_and_hasher(16, rustc_hash::FxBuildHasher);
    for msg in messages {
        if matches!(msg.kind, MessageKind::ToolUse) {
            if let Some(name) = msg.tool_name.as_deref() {
                *map.entry(name.to_owned()).or_insert(0) += 1;
            }
        }
    }
    map
}

// Render the shared design tokens into a CSS :root block. Emitted
// once into the generated stylesheet so both ccaudit and a hand-written
// stylesheet would reference the same variables.
fn build_css_tokens() -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(1024);
    s.push_str(":root{\n");
    let rows: &[(&str, style::Rgb)] = &[
        // Core palette
        ("--bg", style::BG),
        ("--bg2", style::BG2),
        ("--bg3", style::BG3),
        ("--fg", style::FG),
        ("--fg2", style::FG2),
        ("--fg3", style::FG3),
        ("--accent", style::ACCENT),
        ("--cyan", style::CYAN),
        ("--green", style::GREEN),
        ("--yellow", style::YELLOW),
        ("--magenta", style::MAGENTA),
        ("--red", style::RED),
        ("--border", style::BORDER),
        // Semantic kind tokens
        ("--k-user", style::K_USER),
        ("--k-assistant", style::K_ASSISTANT),
        ("--k-tooluse", style::K_TOOLUSE),
        ("--k-toolresult", style::K_TOOLRESULT),
        ("--k-thinking", style::K_THINKING),
        ("--k-system", style::K_SYSTEM),
    ];
    for (name, rgb) in rows {
        let _ = writeln!(s, "  {name}:{};", style::css_hex(*rgb));
    }
    s.push_str("}\n");
    s
}

fn build_hourly_from(messages: &[parse::Message]) -> Vec<[u64; 5]> {
    let mut map: FxHashMap<u64, (u64, u64, u64, u64)> = FxHashMap::default();
    for msg in messages {
        let Some(ts) = msg.timestamp else { continue };
        let Some(tok) = msg.tokens.as_ref() else {
            continue;
        };
        let hour_ts = (ts.timestamp().max(0) as u64 / 3600) * 3600;
        let entry = map.entry(hour_ts).or_default();
        entry.0 += tok.input;
        entry.1 += tok.output;
        entry.2 += tok.cache_read;
        entry.3 += tok.cache_create;
    }
    let mut out: Vec<[u64; 5]> = map
        .into_iter()
        .map(|(t, (i, o, cr, cw))| [t, i, o, cr, cw])
        .collect();
    out.sort_unstable_by_key(|row| row[0]);
    out
}

/// Compact daily rollup shipped alongside `index.json`. Derived from
/// `cache::aggregate(.., Bucket::Day, ..)` — the exact same code path
/// that powers `ccaudit daily`, so the heatmap and the CLI usage table
/// agree to the cent.
///
/// `rows` are flat `[day_idx, project_idx, model_idx, input, output,
/// cache_read, cache_create, cost]`. Strings are interned into the top
/// `p` / `m` / `d` arrays so a year of history stays under ~100 KB.
#[derive(Serialize)]
struct DailyIndex<'a> {
    p: &'a [String], // project names (index space matches `rows[_][1]`)
    m: &'a [String], // model names — empty string for unknown
    d: Vec<String>,  // day strings in YYYY-MM-DD form
    rows: Vec<DailyRow>,
}

// `serde_json` serializes `(i32, i32, i32, u64, u64, u64, u64, f64)` as
// a heterogeneous JSON array — matches the compact wire format the
// `hourly` field already uses.
#[derive(Serialize)]
struct DailyRow(i32, i32, i32, u64, u64, u64, u64, f64);

fn build_daily_index(cache: &LoadedCache) -> DailyIndex<'_> {
    // Preaggs are already cross-session-deduped and priced per-message
    // model at build time, keyed on (day, model_id, project_id). So
    // the "daily" rollup is just a projection: group by (day, project,
    // model) and collect ordered indices for each string dimension.
    let mut day_idx: FxHashMap<i32, i32> = FxHashMap::default();
    let mut days: Vec<i32> = Vec::new();

    let mut rows: Vec<DailyRow> = Vec::with_capacity(cache.preaggs().len());
    for p in cache.preaggs() {
        let di = *day_idx.entry(p.day).or_insert_with(|| {
            let i = i32::try_from(days.len()).unwrap_or(i32::MAX);
            days.push(p.day);
            i
        });
        // project_id == u16::MAX is reserved for providers without a
        // project concept; Claude Code always sets one, but stay defensive.
        let pi = if (p.project_id as usize) < cache.projects.len() {
            i32::from(p.project_id)
        } else {
            -1
        };
        let mi = if p.model_id == u16::MAX {
            -1
        } else {
            i32::from(p.model_id)
        };
        rows.push(DailyRow(
            di,
            pi,
            mi,
            u64::from(p.input),
            u64::from(p.output),
            u64::from(p.cache_read),
            u64::from(p.cache_create),
            p.total_cost(),
        ));
    }

    // Day strings are small but numerous — render once here rather than
    // letting the JS do it per cell. Same YYYY-MM-DD form the existing
    // heatmap keys on, so the lookup stays O(1).
    let d: Vec<String> = days
        .iter()
        .map(|&d| day_to_date(d).format("%Y-%m-%d").to_string())
        .collect();

    DailyIndex {
        p: &cache.projects,
        m: &cache.models,
        d,
        rows,
    }
}

/// One provider's entry in the bundle manifest.
///
/// The web app reads these to populate the source dropdown, so it can
/// offer a switch without a round-trip to ccaudit — every listed
/// provider's payload is already on disk under `out_dir/{id}/`.
#[derive(Serialize)]
pub struct SourceEntry {
    pub id: &'static str,
    pub label: &'static str,
    pub sessions: usize,
    pub cost: f64,
}

/// Write the bundle manifest and the single HTML shell that serves every
/// provider.
///
/// `default_id` is the provider `ccaudit web` was invoked for. The app
/// opens on it and `reset` returns to it, so switching providers in the
/// browser never loses the entry point the user chose on the command
/// line.
pub fn write_shell(
    out_dir: &Path,
    default_id: &str,
    sources: &[SourceEntry],
    key_overrides: &std::collections::BTreeMap<String, String>,
) -> std::io::Result<()> {
    #[derive(Serialize)]
    struct Manifest<'a> {
        default: &'a str,
        sources: &'a [SourceEntry],
    }
    let mut w = BufWriter::new(fs::File::create(out_dir.join("sources.json"))?);
    serde_json::to_writer(
        &mut w,
        &Manifest {
            default: default_id,
            sources,
        },
    )
    .map_err(std::io::Error::other)?;
    w.flush()?;
    drop(w);

    write_index_html(out_dir, key_overrides)
}

// Incremental generate cache. Bump when the session JSON shape, the
// tokenize keep-rules, or the hourly/tool_counts layout change — a
// leftover `.derived` would otherwise look fresh forever.
const WEB_CACHE_VERSION: u32 = 2;
const STAMP_NAME: &str = ".stamp";
const DERIVED_NAME: &str = ".derived";

#[derive(Serialize, Deserialize)]
struct Stamp {
    version: u32,
    digest: u64,
}

// Per-session artifacts that need message bodies to compute. Stored so
// a later generate can skip loading `.msgs` (and rewriting the JSON)
// when the JSONL fingerprint still matches.
#[derive(Serialize, Deserialize)]
struct DerivedSession {
    mtime: u64,
    size: u64,
    /// Messages `s/<hash>.json` holds.
    msg_count: u32,
    /// Bytes `s/<hash>.json` was written with.
    json_len: u64,
    /// Lineage of the per-session cache entry the messages came from
    /// (see `parse::load_messages_since`), 0 when unknown.
    lineage: u64,
    /// Search words from the messages, as ids into the vocabulary saved
    /// beside the entries.
    words: Vec<u32>,
    /// Search words from the title and the session id. Apart from
    /// `words` because a later summary replaces the title rather than
    /// adding to it.
    title_words: Vec<u32>,
    hourly: Vec<[u64; 5]>,
    tool_counts: FxHashMap<String, u32>,
}

#[derive(Deserialize)]
struct DerivedFile {
    version: u32,
    vocab: Vocab,
    entries: Vec<(u64, DerivedSession)>,
}

/// [`DerivedFile`] by reference, for saving.
#[derive(Serialize)]
struct DerivedFileRef<'a> {
    version: u32,
    vocab: &'a Vocab,
    entries: Vec<(u64, &'a DerivedSession)>,
}

struct PerSession {
    path_hash: u64,
    filename: String,
    derived: DerivedSession,
    /// Words not yet given ids, for a rebuilt or extended session.
    new_words: Option<NewWords>,
}

/// A session's words as strings, before they get vocabulary ids.
struct NewWords {
    /// From messages: all of them, or for an extended session only the
    /// new ones, which join the words it already has.
    words: Vec<String>,
    /// From the title and id, which replace the old ones.
    title: Vec<String>,
    extends: bool,
}

/// The search vocabulary, sorted, in one string: word `i` is
/// `text[ends[i - 1]..ends[i]]`. One allocation to load rather than one
/// per word, and a sorted list to binary-search rather than a map to
/// build.
#[derive(Serialize, Deserialize, Default)]
struct Vocab {
    text: String,
    ends: Vec<u32>,
}

impl Vocab {
    const fn len(&self) -> usize {
        self.ends.len()
    }

    fn word(&self, i: usize) -> &str {
        let start = i
            .checked_sub(1)
            .and_then(|p| self.ends.get(p))
            .map_or(0, |&e| e as usize);
        let end = self.ends.get(i).map_or(start, |&e| e as usize);
        self.text.get(start..end).unwrap_or_default()
    }

    fn find(&self, word: &str) -> Option<u32> {
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.word(mid).cmp(word) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(mid as u32),
            }
        }
        None
    }

    /// Whether `ends` walks `text` forward, in bounds, on char
    /// boundaries — what [`Vocab::word`] needs from a file it loaded.
    fn is_well_formed(&self) -> bool {
        let mut start = 0;
        self.ends.iter().all(|&e| {
            let e = e as usize;
            let ok = start <= e && self.text.is_char_boundary(e) && e <= self.text.len();
            start = e;
            ok
        })
    }

    fn push(&mut self, word: &str) {
        self.text.push_str(word);
        self.ends.push(self.text.len() as u32);
    }
}

/// Ids for words: a loaded vocabulary's index for words it has, the
/// next free ids for those it doesn't.
struct Interner {
    vocab: Vocab,
    added: Vec<String>,
    added_ids: FxHashMap<String, u32>,
}

impl Interner {
    fn id(&mut self, word: String) -> u32 {
        if let Some(id) = self.vocab.find(&word) {
            return id;
        }
        if let Some(&id) = self.added_ids.get(&word) {
            return id;
        }
        let id = (self.vocab.len() + self.added.len()) as u32;
        let _ = self.added_ids.insert(word.clone(), id);
        self.added.push(word);
        id
    }
}

fn session_json_name(path: &Path) -> String {
    format!("{:016x}.json", path_hash(path))
}

fn session_fingerprint(session: &parse::Session) -> (u64, u64) {
    session
        .fingerprint
        .or_else(|| parse::file_fingerprint(&session.file_path))
        .unwrap_or((0, 0))
}

const fn absorb(h: &mut u64, x: u64) {
    *h ^= x;
    *h = h.wrapping_mul(0x0100_0000_01b3);
}

/// Fingerprint of everything `index.json` / `search.json` depend on.
/// JSONL mtime+size catch content edits; preagg costs catch a price-table
/// rebuild that would otherwise leave the heatmap showing yesterday's rates.
fn input_digest(projects: &[Project], cache: &LoadedCache) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325;
    absorb(&mut h, u64::from(WEB_CACHE_VERSION));
    for project in projects {
        absorb(&mut h, crate::source::fnv1a(project.name.as_bytes()));
        for session in &project.sessions {
            absorb(&mut h, path_hash(&session.file_path));
            let (mt, sz) = session_fingerprint(session);
            absorb(&mut h, mt);
            absorb(&mut h, sz);
            absorb(&mut h, session.cost.to_bits());
            absorb(&mut h, u64::from(session.msg_count));
        }
    }
    for p in cache.preaggs() {
        absorb(&mut h, p.day as u64);
        absorb(&mut h, u64::from(p.project_id));
        absorb(&mut h, u64::from(p.model_id));
        absorb(&mut h, u64::from(p.input));
        absorb(&mut h, u64::from(p.output));
        absorb(&mut h, u64::from(p.cache_read));
        absorb(&mut h, u64::from(p.cache_create));
        absorb(&mut h, p.cost_input.to_bits());
        absorb(&mut h, p.cost_output.to_bits());
        absorb(&mut h, p.cost_cache_read.to_bits());
        absorb(&mut h, p.cost_cache_create.to_bits());
    }
    h
}

fn read_stamp(out_dir: &Path) -> Option<Stamp> {
    let bytes = fs::read(out_dir.join(STAMP_NAME)).ok()?;
    postcard::from_bytes(&bytes).ok()
}

fn write_stamp(out_dir: &Path, digest: u64) -> std::io::Result<()> {
    let bytes = postcard::to_allocvec(&Stamp {
        version: WEB_CACHE_VERSION,
        digest,
    })
    .map_err(std::io::Error::other)?;
    fs::write(out_dir.join(STAMP_NAME), bytes)
}

fn load_derived(out_dir: &Path) -> (Vocab, FxHashMap<u64, DerivedSession>) {
    let Ok(bytes) = fs::read(out_dir.join(DERIVED_NAME)) else {
        return (Vocab::default(), FxHashMap::default());
    };
    let Ok(file) = postcard::from_bytes::<DerivedFile>(&bytes) else {
        return (Vocab::default(), FxHashMap::default());
    };
    let n = file.vocab.len();
    let in_vocab = |d: &DerivedSession| {
        d.words
            .iter()
            .chain(&d.title_words)
            .all(|&id| (id as usize) < n)
    };
    if file.version != WEB_CACHE_VERSION
        || !file.vocab.is_well_formed()
        || !file.entries.iter().all(|(_, d)| in_vocab(d))
    {
        return (Vocab::default(), FxHashMap::default());
    }
    (file.vocab, file.entries.into_iter().collect())
}

fn save_derived(out_dir: &Path, vocab: &Vocab, per_session: &[PerSession]) -> std::io::Result<()> {
    let bytes = postcard::to_allocvec(&DerivedFileRef {
        version: WEB_CACHE_VERSION,
        vocab,
        entries: per_session
            .iter()
            .map(|ps| (ps.path_hash, &ps.derived))
            .collect(),
    })
    .map_err(std::io::Error::other)?;
    fs::write(out_dir.join(DERIVED_NAME), bytes)
}

fn is_fresh(out_dir: &Path, projects: &[Project], digest: u64) -> bool {
    let Some(stamp) = read_stamp(out_dir) else {
        return false;
    };
    if stamp.version != WEB_CACHE_VERSION || stamp.digest != digest {
        return false;
    }
    if !out_dir.join("index.json").is_file() || !out_dir.join("search.json").is_file() {
        return false;
    }
    // Spot-check every session file the stamp claims to cover. A wiped
    // `s/` with a leftover stamp would otherwise serve a 404 on click.
    let sessions_dir = out_dir.join("s");
    projects
        .iter()
        .flat_map(|p| p.sessions.iter())
        .all(|s| sessions_dir.join(session_json_name(&s.file_path)).is_file())
}

fn prune_session_files(dir: &Path, keep: &FxHashSet<&str>) -> std::io::Result<()> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for ent in rd {
        let ent = ent?;
        let name = ent.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !keep.contains(name_str) {
            let _ = fs::remove_file(ent.path());
        }
    }
    Ok(())
}

/// Write `messages` as a session's JSON array; returns its length in
/// bytes.
fn write_session_json(path: &Path, messages: &[parse::Message]) -> std::io::Result<u64> {
    // Large sessions run to tens of MB: a big buffer keeps that to a few
    // hundred `write` calls instead of thousands.
    let mut w = BufWriter::with_capacity(256 << 10, fs::File::create(path)?);
    serde_json::to_writer(&mut w, messages).map_err(std::io::Error::other)?;
    let file = w
        .into_inner()
        .map_err(std::io::IntoInnerError::into_error)?;
    Ok(file.metadata()?.len())
}

/// Search words from the message kinds search covers.
fn message_words(messages: &[parse::Message]) -> Vec<String> {
    let mut words: FxHashSet<String> = FxHashSet::default();
    for msg in messages {
        match msg.kind {
            MessageKind::User | MessageKind::Assistant | MessageKind::ToolUse => {
                tokenize_into(&msg.content, &mut words);
            }
            _ => {}
        }
    }
    words.into_iter().collect()
}

/// Search words from the session's title and id.
fn title_words(session: &parse::Session) -> Vec<String> {
    // `summary` is the title the UI shows and never appears in
    // `messages`, so without this a word from a session's visible
    // title couldn't find it.
    let mut title: FxHashSet<String> = FxHashSet::default();
    if let Some(s) = session.summary.as_deref() {
        tokenize_into(s, &mut title);
    }
    // Whole id, not tokenized: a UUID would split into five hex
    // chunks, none of which a pasted id prefix-matches.
    let _ = title.insert(session.id.to_lowercase());
    title.into_iter().collect()
}

/// A rebuilt session's entry, all but the word ids, and the words to
/// give ids.
fn derive_from_messages(
    session: &parse::Session,
    messages: &[parse::Message],
    json_len: u64,
    lineage: u64,
) -> (DerivedSession, NewWords) {
    let (mtime, size) = session_fingerprint(session);
    let derived = DerivedSession {
        mtime,
        size,
        msg_count: u32::try_from(messages.len()).unwrap_or(u32::MAX),
        json_len,
        lineage,
        words: Vec::new(),
        title_words: Vec::new(),
        hourly: build_hourly_from(messages),
        tool_counts: build_tool_counts_from(messages),
    };
    let words = NewWords {
        words: message_words(messages),
        title: title_words(session),
        extends: false,
    };
    (derived, words)
}

/// Bring `prior` — an entry whose log has since grown — up to date from
/// only the messages added since, when the per-session cache can say
/// which those are. `None` means rebuild the session instead.
///
/// The messages go on the end of `s/<hash>.json`, and counts, hourly
/// totals and words fold in. Each is a sum or a union over messages,
/// so the result is what a rebuild from every message gives.
fn extend_derived(
    session: &parse::Session,
    json_path: &Path,
    mut prior: DerivedSession,
) -> Option<(DerivedSession, NewWords)> {
    let added = parse::load_messages_since(&session.file_path, prior.lineage, prior.msg_count)?;
    prior.json_len =
        append_session_json(json_path, prior.json_len, prior.msg_count, &added).ok()?;
    prior.msg_count = prior
        .msg_count
        .saturating_add(u32::try_from(added.len()).unwrap_or(u32::MAX));
    (prior.mtime, prior.size) = session_fingerprint(session);
    merge_hourly(&mut prior.hourly, build_hourly_from(&added));
    for (tool, n) in build_tool_counts_from(&added) {
        *prior.tool_counts.entry(tool).or_insert(0) += n;
    }
    let words = NewWords {
        words: message_words(&added),
        title: title_words(session),
        extends: true,
    };
    Some((prior, words))
}

/// Add `more` into `hourly`; both are sorted by hour, as
/// [`build_hourly_from`] returns them.
fn merge_hourly(hourly: &mut Vec<[u64; 5]>, more: Vec<[u64; 5]>) {
    for row in more {
        match hourly.binary_search_by_key(&row[0], |r| r[0]) {
            Ok(i) => {
                if let Some(have) = hourly.get_mut(i) {
                    for (a, b) in have.iter_mut().zip(row).skip(1) {
                        *a += b;
                    }
                }
            }
            Err(i) => hourly.insert(i, row),
        }
    }
}

/// Append `added` to the session JSON array at `path`, which holds
/// `had` messages in `len` bytes as this code wrote it. Returns the new
/// length. Fails, changing nothing, when the file isn't that.
fn append_session_json(
    path: &Path,
    len: u64,
    had: u32,
    added: &[parse::Message],
) -> std::io::Result<u64> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    let mut last = [0u8; 1];
    let close = len
        .checked_sub(1)
        .ok_or_else(|| std::io::Error::other("empty session JSON"))?;
    let _ = file.seek(SeekFrom::Start(close))?;
    file.read_exact(&mut last)?;
    if file.metadata()?.len() != len || last != *b"]" {
        return Err(std::io::Error::other(
            "session JSON changed since it was written",
        ));
    }
    if added.is_empty() {
        return Ok(len);
    }
    // Over the closing `]`: `,` and the new elements, then `]` again —
    // the bytes `serde_json` writes for the whole array.
    let _ = file.seek(SeekFrom::Start(close))?;
    let mut w = BufWriter::with_capacity(256 << 10, file);
    for (i, msg) in added.iter().enumerate() {
        if i > 0 || had > 0 {
            w.write_all(b",")?;
        }
        serde_json::to_writer(&mut w, msg).map_err(std::io::Error::other)?;
    }
    w.write_all(b"]")?;
    let file = w
        .into_inner()
        .map_err(std::io::IntoInnerError::into_error)?;
    Ok(file.metadata()?.len())
}

/// Write `search.json` — `{"w":{word:[session,…],…}}`, each session by
/// its position in `index.json` — and return the vocabulary: the words
/// still in use, sorted, with every entry's ids renumbered to match.
///
/// Built from word ids rather than strings, into one flat array of
/// postings rather than a list per word: hashing every word of every
/// session into a map was most of what a generate after a single new
/// turn cost.
// Ids index `counts`/`seen_in`/`starts`: they are below `total`, as
// `load_derived` checks and `Interner` assigns. `pos` stays below
// `slots.len()`, the sum of `counts`.
#[allow(clippy::indexing_slicing)]
fn write_search_index(
    path: &Path,
    words: Interner,
    per_session: &mut [PerSession],
) -> std::io::Result<Vocab> {
    let Interner { vocab, added, .. } = words;
    let total = vocab.len() + added.len();
    let ids = |d: &DerivedSession| -> Vec<u32> {
        d.words.iter().chain(&d.title_words).copied().collect()
    };

    // Postings by word id, in session order, packed as one array: count
    // each word's sessions, then fill. A word in both a session's
    // messages and its title still gets one posting — `seen_in` remembers
    // the session each word was last counted for.
    let mut counts = vec![0u32; total];
    let mut seen_in = vec![u32::MAX; total];
    for (flat, ps) in per_session.iter().enumerate() {
        for id in ids(&ps.derived) {
            let id = id as usize;
            if seen_in[id] != flat as u32 {
                seen_in[id] = flat as u32;
                counts[id] += 1;
            }
        }
    }
    let mut starts = Vec::with_capacity(total + 1);
    let mut sum = 0u32;
    starts.push(0);
    for &c in &counts {
        sum += c;
        starts.push(sum);
    }
    let mut slots = vec![0u32; sum as usize];
    let mut fill = starts.clone();
    seen_in.fill(u32::MAX);
    for (flat, ps) in per_session.iter().enumerate() {
        for id in ids(&ps.derived) {
            let id = id as usize;
            if seen_in[id] != flat as u32 {
                seen_in[id] = flat as u32;
                let pos = fill[id] as usize;
                slots[pos] = flat as u32;
                fill[id] += 1;
            }
        }
    }

    // The words still in use, in sorted order: the loaded vocabulary's
    // (already sorted) merged with the new ones. Words no session names
    // any more drop out, so the vocabulary follows the history.
    let base = vocab.len();
    let mut new_order: Vec<usize> = (0..added.len()).filter(|&i| counts[base + i] > 0).collect();
    new_order.sort_unstable_by(|&a, &b| added[a].cmp(&added[b]));
    let mut old = (0..base).filter(|&i| counts[i] > 0).peekable();
    let mut new = new_order.into_iter().map(|i| base + i).peekable();
    let word = |id: usize| -> &str {
        if id < base {
            vocab.word(id)
        } else {
            &added[id - base]
        }
    };

    let mut kept = Vocab::default();
    let mut remap = vec![u32::MAX; total];
    let mut w = BufWriter::with_capacity(1 << 20, fs::File::create(path)?);
    let mut num = itoa::Buffer::new();
    w.write_all(b"{\"w\":{")?;
    loop {
        let id = match (old.peek(), new.peek()) {
            (Some(&o), Some(&n)) if word(o) <= word(n) => old.next(),
            (_, Some(_)) => new.next(),
            (Some(_), None) => old.next(),
            (None, None) => None,
        };
        let Some(id) = id else { break };
        let text = word(id);
        if kept.len() > 0 {
            w.write_all(b",")?;
        }
        remap[id] = kept.len() as u32;
        kept.push(text);
        write_json_str(&mut w, text)?;
        w.write_all(b":[")?;
        let list = &slots[starts[id] as usize..starts[id + 1] as usize];
        for (j, flat) in list.iter().enumerate() {
            if j > 0 {
                w.write_all(b",")?;
            }
            w.write_all(num.format(*flat).as_bytes())?;
        }
        w.write_all(b"]")?;
    }
    w.write_all(b"}}")?;
    w.flush()?;

    for ps in per_session.iter_mut() {
        let d = &mut ps.derived;
        for id in d.words.iter_mut().chain(d.title_words.iter_mut()) {
            *id = remap[*id as usize];
        }
    }
    Ok(kept)
}

/// `s` as a JSON string. Search words are letters, digits and `_`, which
/// need no escaping; anything else goes through `serde_json`.
fn write_json_str(w: &mut impl Write, s: &str) -> std::io::Result<()> {
    if s.bytes().all(|b| b >= 0x20 && b != b'"' && b != b'\\') {
        w.write_all(b"\"")?;
        w.write_all(s.as_bytes())?;
        w.write_all(b"\"")
    } else {
        serde_json::to_writer(w, s).map_err(std::io::Error::other)
    }
}

/// A session's messages and the lineage of the cache entry they came
/// from — 0 when they had to be parsed from the log instead.
fn load_session_messages(session: &parse::Session) -> (Vec<parse::Message>, u64) {
    parse::load_messages_with_lineage(&session.file_path)
        .or_else(|| parse::parse_session(&session.file_path).map(|s| (s.messages, 0)))
        .unwrap_or_default()
}

#[allow(clippy::print_stderr)]
fn report_wrote(out_dir: &Path, projects: &[Project], quiet: bool) {
    if quiet {
        return;
    }
    let index_size = fs::metadata(out_dir.join("index.json"))
        .map(|m| m.len())
        .unwrap_or(0);
    let total_session_files: usize = projects.iter().map(|p| p.sessions.len()).sum();
    eprintln!(
        "wrote {} ({} index + {} session files)",
        out_dir.display(),
        fmt_bytes(index_size),
        total_session_files
    );
}

// Prints build-stats lines ("search index: …KB", "wrote …") to stderr
// so the user sees what the `ccaudit web` run produced. Suppressed when
// `CCAUDIT_QUIET=1` (set by the bench harness and any caller that
// invokes generate in a loop).
//
// `out_dir` is one provider's subdirectory of the bundle — the shared
// HTML shell above it is written once by [`write_shell`].
//
// Warm runs skip work whose JSONL fingerprint hasn't moved: session
// JSON files are keyed by path hash (stable across project reorder),
// `.derived` remembers per-session search words / hourly / tool counts,
// and `.stamp` lets an unchanged tree return without rewriting the
// 100s-of-MB `s/` tree at all.
#[allow(clippy::print_stderr)]
pub fn generate(projects: &[Project], cache: &LoadedCache, out_dir: &Path) -> std::io::Result<()> {
    use rayon::prelude::*;
    let quiet = std::env::var_os("CCAUDIT_QUIET").is_some();
    let prof = std::env::var_os("CCAUDIT_PROF").is_some();
    let t0 = std::time::Instant::now();
    let digest = input_digest(projects, cache);

    if is_fresh(out_dir, projects, digest) {
        report_wrote(out_dir, projects, quiet);
        if prof {
            eprintln!("web: skip ({:?})", t0.elapsed());
        }
        return Ok(());
    }

    let sessions_dir = out_dir.join("s");
    fs::create_dir_all(&sessions_dir)?;

    let all_sessions: Vec<&parse::Session> =
        projects.iter().flat_map(|p| p.sessions.iter()).collect();

    // Each session's entry from the last generate, moved out so the
    // parallel pass below owns it; what's left belongs to logs gone since.
    let (vocab, mut derived) = load_derived(out_dir);
    let prior: Vec<Option<DerivedSession>> = all_sessions
        .iter()
        .map(|s| derived.remove(&path_hash(&s.file_path)))
        .collect();
    drop(derived);
    let hits = AtomicUsize::new(0);
    let extended = AtomicUsize::new(0);
    let misses = AtomicUsize::new(0);

    // Parallel: reuse a session whose JSONL fingerprint still matches
    // its entry + `s/<hash>.json`; extend one whose log only grew from
    // the messages it gained; otherwise load `.msgs` once, write the
    // JSON, and derive search words / hourly / tool counts — then drop
    // the messages. This is the only place that touches `.msgs` during
    // web generate.
    let per_session: Vec<std::io::Result<PerSession>> = all_sessions
        .par_iter()
        .zip(prior.into_par_iter())
        .map(|(session, prior)| {
            let path_hash = path_hash(&session.file_path);
            let filename = session_json_name(&session.file_path);
            let json_path = sessions_dir.join(&filename);
            let (mtime, size) = session_fingerprint(session);
            let fresh = |d: &DerivedSession| d.mtime == mtime && d.size == size;
            let (derived, new_words) = match prior {
                Some(mut d) if fresh(&d) => {
                    if !json_path.is_file() {
                        let (messages, lineage) = load_session_messages(session);
                        d.json_len = write_session_json(&json_path, &messages)?;
                        d.lineage = lineage;
                    }
                    let _ = hits.fetch_add(1, Ordering::Relaxed);
                    (d, None)
                }
                prior => {
                    if let Some((d, words)) =
                        prior.and_then(|d| extend_derived(session, &json_path, d))
                    {
                        let _ = extended.fetch_add(1, Ordering::Relaxed);
                        (d, Some(words))
                    } else {
                        let _ = misses.fetch_add(1, Ordering::Relaxed);
                        let (messages, lineage) = load_session_messages(session);
                        let json_len = write_session_json(&json_path, &messages)?;
                        let (d, words) =
                            derive_from_messages(session, &messages, json_len, lineage);
                        (d, Some(words))
                    }
                }
            };
            Ok(PerSession {
                path_hash,
                filename,
                derived,
                new_words,
            })
        })
        .collect();
    let mut per_session: Vec<PerSession> = per_session
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()?;

    let keep: FxHashSet<&str> = per_session.iter().map(|ps| ps.filename.as_str()).collect();
    prune_session_files(&sessions_dir, &keep)?;

    let mut interner = Interner {
        vocab,
        added: Vec::new(),
        added_ids: FxHashMap::default(),
    };
    for ps in &mut per_session {
        let Some(new) = ps.new_words.take() else {
            continue;
        };
        let d = &mut ps.derived;
        let ids = new.words.into_iter().map(|w| interner.id(w));
        if new.extends {
            d.words.extend(ids);
            d.words.sort_unstable();
            d.words.dedup();
        } else {
            d.words = ids.collect();
        }
        d.title_words = new.title.into_iter().map(|w| interner.id(w)).collect();
    }
    let search_path = out_dir.join("search.json");
    let vocab = write_search_index(&search_path, interner, &mut per_session)?;
    save_derived(out_dir, &vocab, &per_session)?;

    // `per_session` is in flat project→session order, the order
    // `all_sessions` walked, so re-walking the projects tree pairs each
    // session with its entry. The index borrows from both.
    let mut entries = per_session.iter();
    let index: Vec<IndexProject> = projects
        .iter()
        .map(|project| IndexProject {
            name: &project.name,
            sessions: project
                .sessions
                .iter()
                .zip(&mut entries)
                .map(|(session, ps)| IndexSession {
                    id: &session.id,
                    resume_id: crate::source::claude_code::resume_target_of(&session.file_path)
                        .unwrap_or_else(|| session.id.clone()),
                    cwd: session.cwd.as_deref(),
                    summary: session.summary.as_deref(),
                    first_user_msg: session.first_user_msg.as_deref(),
                    total_input_tokens: session.total_input_tokens,
                    total_output_tokens: session.total_output_tokens,
                    total_cache_read: session.total_cache_read,
                    total_cache_create: session.total_cache_create,
                    started_at: session.started_at.map(|t| t.to_rfc3339()),
                    ended_at: session.ended_at.map(|t| t.to_rfc3339()),
                    turn_count: session.turn_count,
                    model: session.model.as_deref(),
                    msg_count: session.msg_count as usize,
                    cost: session.cost,
                    cost_input: session.cost_input,
                    cost_output: session.cost_output,
                    cost_cache_read: session.cost_cache_read,
                    cost_cache_create: session.cost_cache_create,
                    file: &ps.filename,
                    hourly: &ps.derived.hourly,
                    tool_counts: &ps.derived.tool_counts,
                })
                .collect(),
        })
        .collect();

    // Single top-level document for the web client: `projects` is the
    // existing session/message tree; `daily` is derived from the shared
    // aggregation cache (same substrate as `ccaudit daily`) so the
    // heatmap can't drift from the CLI numbers. One fetch, one HTTP
    // cache entry, one source of truth.
    #[derive(Serialize)]
    struct Index<'a> {
        projects: &'a [IndexProject<'a>],
        daily: DailyIndex<'a>,
    }
    let daily = build_daily_index(cache);
    let index_doc = Index {
        projects: &index,
        daily,
    };
    let index_path = out_dir.join("index.json");
    let mut index_w = BufWriter::with_capacity(256 << 10, fs::File::create(&index_path)?);
    serde_json::to_writer(&mut index_w, &index_doc).map_err(std::io::Error::other)?;
    index_w.flush()?;
    drop(index_w);

    let search_size = fs::metadata(&search_path).map(|m| m.len()).unwrap_or(0);
    if !quiet {
        eprintln!("search index: {}", fmt_bytes(search_size));
    }
    report_wrote(out_dir, projects, quiet);

    // Stamp last: it's the commit bit. A crash before this line leaves
    // the previous stamp (or none), so the next run rebuilds rather than
    // serving a half-written tree.
    write_stamp(out_dir, digest)?;

    if prof {
        let hits = hits.load(Ordering::Relaxed);
        let misses = misses.load(Ordering::Relaxed);
        let extended = extended.load(Ordering::Relaxed);
        eprintln!(
            "web: {hits} cached, {misses} rebuilt, {extended} extended ({:?})",
            t0.elapsed()
        );
    }
    Ok(())
}

/// Byte counts for the build-stats lines. Below a kilobyte the count is
/// printed in bytes: a provider with one short session has a real index
/// of a few dozen bytes, and rounding it to `0KB` reads as a failure.
fn fmt_bytes(n: u64) -> String {
    if n < 1024 {
        format!("{n}B")
    } else {
        format!("{:.0}KB", n as f64 / 1024.0)
    }
}

// The HTML shell is provider-agnostic: it ships the app, and the app
// picks which `{source}/index.json` to load from `sources.json`. Written
// once per bundle rather than once per provider.
fn write_index_html(
    out_dir: &Path,
    key_overrides: &std::collections::BTreeMap<String, String>,
) -> std::io::Result<()> {
    let out_file = out_dir.join("index.html");
    let mut f = BufWriter::new(fs::File::create(&out_file)?);
    f.write_all(b"<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n<meta name=\"color-scheme\" content=\"dark\">\n<meta name=\"description\" content=\"Browse coding-agent session logs - projects, token usage, costs, and full message history.\">\n<meta property=\"og:title\" content=\"ccaudit\">\n<meta property=\"og:description\" content=\"Coding-agent session log browser.\">\n<meta property=\"og:type\" content=\"website\">\n<title>ccaudit</title>\n<link rel=\"icon\" href=\"data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32'><rect width='32' height='32' rx='6' fill='%230d0d0f'/><text x='16' y='22' font-size='18' text-anchor='middle' fill='%236e9eff' font-family='monospace'>cc</text></svg>\">\n<style>")?;
    // Swap the `/* TOKENS */` placeholder with a :root block generated
    // from the shared design tokens. One source of truth (style.rs).
    // Spaces around `TOKENS` are required — prettier normalizes the
    // marker to that form, so the literal here must match. The
    // assert below catches a refactor that drops/renames the marker;
    // without it the design-token block silently disappears.
    assert!(
        CSS.contains(TOKEN_MARKER),
        "src/web/style.css must contain `{TOKEN_MARKER}` so the build can splice in the design tokens",
    );
    let css = CSS.replacen(TOKEN_MARKER, &build_css_tokens(), 1);
    f.write_all(css.as_bytes())?;
    f.write_all(b"</style>\n</head>\n<body>\n<div id=\"narrow\" role=\"alert\"><strong>ccaudit is desktop-only</strong>The views are dense and table-heavy \xe2\x80\x94 they need a wider viewport than this device offers. Open ccaudit on a laptop or desktop browser.</div>\n<div id=\"app\">\n  <header>\n    <div class=\"bar\">\n      <button id=\"back\" onclick=\"goBack()\" class=\"hidden\" aria-label=\"back\">&larr;</button>\n      <nav id=\"crumbs\" class=\"crumbs\" aria-label=\"breadcrumb\">\n        <span class=\"crumb-lbl\">project:</span><a id=\"crumb-p\" class=\"crumb dim\" onclick=\"crumbClickP()\" role=\"button\" tabindex=\"0\">\xe2\x80\x94</a>\n        <span class=\"crumb-sep\" aria-hidden=\"true\">/</span>\n        <span class=\"crumb-lbl\">session:</span><a id=\"crumb-s\" class=\"crumb dim\" onclick=\"crumbClickS()\" role=\"button\" tabindex=\"0\">\xe2\x80\x94</a>\n      </nav>\n      <div class=\"filterset\" role=\"toolbar\" aria-label=\"filters\">\n        <input id=\"search\" type=\"search\" placeholder=\"/ search\" autocomplete=\"off\" spellcheck=\"false\" aria-label=\"search\">\n        <button class=\"pbtn reset\" onclick=\"resetAll()\" title=\"clear all filters / sort / scope (r)\" aria-label=\"reset filters\">reset</button>\n        <input id=\"dfrom\" type=\"date\" class=\"dateinp\" title=\"from date\" aria-label=\"from date\">\n        <input id=\"dto\" type=\"date\" class=\"dateinp\" title=\"to date\" aria-label=\"to date\">\n        <div class=\"presets\" role=\"group\" aria-label=\"date preset\">\n          <button class=\"pbtn\" data-days=\"7\" onclick=\"setDateRange(7)\">7d</button>\n          <button class=\"pbtn\" data-days=\"30\" onclick=\"setDateRange(30)\">30d</button>\n          <button class=\"pbtn\" data-days=\"90\" onclick=\"setDateRange(90)\">90d</button>\n          <button class=\"pbtn\" data-days=\"0\" onclick=\"setDateRange(null)\">all</button>\n        </div>\n        <div id=\"mfilt\" class=\"drop\" data-drop=\"model\" title=\"filter by model\"></div>\n        <div id=\"sfilt\" class=\"drop\" data-drop=\"source\" title=\"switch provider (reset returns to the one this bundle opened with)\"></div>\n      </div>\n      <button id=\"keyhelp-btn\" class=\"pbtn\" onclick=\"toggleKeyHelp()\" title=\"keyboard shortcuts (?)\" aria-label=\"keyboard shortcuts\">?</button>\n    </div>\n  </header>\n  <main id=\"main\" role=\"main\"><div class=\"loading\" role=\"status\" aria-live=\"polite\">loading...</div></main>\n  <button id=\"btt\" onclick=\"document.getElementById('main').scrollTo({top:0,behavior:'smooth'})\" title=\"back to top\" aria-label=\"back to top\">\xe2\x86\x91</button>\n</div>\n<script>\n")?;
    // Emitted before app.js so its `const REBIND` sees the binding.
    let (keymap, _) = crate::keymap::Keymap::new(key_overrides);
    let rebind = serde_json::to_string(&keymap.web_rebind()).unwrap_or_else(|_| String::from("{}"));
    f.write_all(format!("var CCAUDIT_REBIND = {rebind};\n").as_bytes())?;
    f.write_all(UTIL.as_bytes())?;
    f.write_all(JS.as_bytes())?;
    f.write_all(b"\n</script>\n</body>\n</html>")?;
    f.flush()
}

/// Split `text` into searchable terms. Must match the client's
/// `tokenize()` exactly — a term one side emits and the other doesn't is
/// a silently unmatchable query. Cases pinned in `src/web/test.js`.
///
/// Kept: ≥3 chars containing a letter; ≥2 when any char is non-ASCII
/// (CJK words are short); all-digit runs of 2–6 chars (`404`, `2026`),
/// bounded so hex blobs don't flood the vocabulary.
fn tokenize_into(text: &str, out: &mut FxHashSet<String>) {
    let mut cur = String::new();
    for c in text.chars() {
        // ASCII first: for it `is_alphanumeric` and `to_lowercase` reduce
        // to their ASCII forms, without the Unicode tables.
        if c.is_ascii() {
            if c.is_ascii_alphanumeric() || c == '_' {
                cur.push(c.to_ascii_lowercase());
                continue;
            }
        } else if c.is_alphanumeric() {
            cur.extend(c.to_lowercase());
            continue;
        }
        if !cur.is_empty() {
            keep_term(&mut cur, out);
        }
    }
    if !cur.is_empty() {
        keep_term(&mut cur, out);
    }
}

// Applies the keep-rule then clears the buffer for the next run. A term
// already in `out` is dropped before anything is copied: most of a
// session's terms repeat, and each copy was an allocation.
fn keep_term(cur: &mut String, out: &mut FxHashSet<String>) {
    if !out.contains(cur.as_str()) && is_kept(cur) {
        let _ = out.insert(cur.clone());
    }
    cur.clear();
}

fn is_kept(term: &str) -> bool {
    let n = term.chars().count();
    if term.chars().any(char::is_alphabetic) {
        n >= 3 || (!term.is_ascii() && n >= 2)
    } else {
        (2..=6).contains(&n) && term.chars().all(|c| c.is_ascii_digit())
    }
}

const CSS: &str = include_str!("web/style.css");
const TOKEN_MARKER: &str = "/* TOKENS */";

// Pure helpers (no DOM, no state). Prepended to JS so app.js can treat
// these functions as globals. Also loadable standalone for testing —
// see `src/web/test.html`.
const UTIL: &str = include_str!("web/util.js");
const JS: &str = include_str!("web/app.js");

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<String> {
        let mut set = FxHashSet::default();
        tokenize_into(s, &mut set);
        let mut v: Vec<String> = set.into_iter().collect();
        v.sort();
        v
    }

    /// Mirror of the `tokenize` suite in `src/web/test.js` so drift fails
    /// a build instead of quietly degrading search.
    #[test]
    fn tokenize_matches_js_contract() {
        assert_eq!(toks("Hello World"), ["hello", "world"]);
        assert_eq!(toks("a be the"), ["the"]);
        assert_eq!(toks("foo_bar, baz-qux"), ["baz", "foo_bar", "qux"]);
        assert_eq!(toks("404 2026 8080"), ["2026", "404", "8080"]);
        assert_eq!(toks("1234567 12345678"), Vec::<String>::new());
        assert_eq!(toks("7"), Vec::<String>::new());
        assert_eq!(toks("日本"), ["日本"]);
        assert_eq!(toks("café"), ["café"]);
        assert_eq!(toks("oauth2 utf8"), ["oauth2", "utf8"]);
        assert_eq!(toks(""), Vec::<String>::new());
    }

    #[test]
    fn tokenize_lowercases_and_splits_on_non_word_chars() {
        assert_eq!(
            toks("ERROR:  Timeout\n\tretry"),
            ["error", "retry", "timeout"]
        );
    }

    #[test]
    fn session_json_name_is_stable_hex() {
        let a = session_json_name(Path::new("/tmp/foo.jsonl"));
        let b = session_json_name(Path::new("/tmp/foo.jsonl"));
        assert_eq!(a, b);
        assert_eq!(a.len(), 21);
        assert!(
            Path::new(&a)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json")),
            "{a}"
        );
        assert!(
            a.as_bytes().iter().take(16).all(u8::is_ascii_hexdigit),
            "{a}"
        );
        assert_ne!(session_json_name(Path::new("/tmp/bar.jsonl")), a);
    }

    /// A session whose words are given as strings, for `write_search_index`.
    fn session_with(words: &[&str], title: &[&str]) -> PerSession {
        PerSession {
            path_hash: 0,
            filename: String::new(),
            derived: DerivedSession {
                mtime: 0,
                size: 0,
                msg_count: 0,
                json_len: 0,
                lineage: 0,
                words: Vec::new(),
                title_words: Vec::new(),
                hourly: Vec::new(),
                tool_counts: FxHashMap::default(),
            },
            new_words: Some(NewWords {
                words: words.iter().map(|w| (*w).to_owned()).collect(),
                title: title.iter().map(|w| (*w).to_owned()).collect(),
                extends: false,
            }),
        }
    }

    /// One generate's interning and search index over `sessions`, as
    /// `generate` runs them; returns `search.json`'s `w` and the vocab.
    fn index_round(
        vocab: Vocab,
        sessions: &mut [PerSession],
    ) -> (std::collections::BTreeMap<String, Vec<u32>>, Vocab) {
        let mut interner = Interner {
            vocab,
            added: Vec::new(),
            added_ids: FxHashMap::default(),
        };
        for ps in sessions.iter_mut() {
            if let Some(new) = ps.new_words.take() {
                ps.derived.words = new.words.into_iter().map(|w| interner.id(w)).collect();
                ps.derived.title_words = new.title.into_iter().map(|w| interner.id(w)).collect();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("search.json");
        let vocab = write_search_index(&path, interner, sessions).unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let w = serde_json::from_value(doc["w"].clone()).unwrap();
        (w, vocab)
    }

    /// The postings a plain word → sessions map gives.
    fn naive(sessions: &[(&[&str], &[&str])]) -> std::collections::BTreeMap<String, Vec<u32>> {
        let mut out = std::collections::BTreeMap::<String, Vec<u32>>::default();
        for (flat, (words, title)) in sessions.iter().enumerate() {
            let mut seen = std::collections::BTreeSet::new();
            for w in words.iter().chain(title.iter()) {
                if seen.insert(*w) {
                    out.entry((*w).to_owned()).or_default().push(flat as u32);
                }
            }
        }
        out
    }

    #[test]
    fn search_index_matches_a_plain_map_across_generates() {
        let first: [(&[&str], &[&str]); 3] = [
            (&["apple", "zebra", "mango"], &["apple", "title"]),
            (&["mango", "kiwi"], &["sess-2"]),
            (&["zebra", "a\"quote"], &[]),
        ];
        let mut sessions: Vec<PerSession> = first.iter().map(|(w, t)| session_with(w, t)).collect();
        let (w, vocab) = index_round(Vocab::default(), &mut sessions);
        assert_eq!(w, naive(&first));
        let words: Vec<&str> = (0..vocab.len()).map(|i| vocab.word(i)).collect();
        let mut sorted = words.clone();
        sorted.sort_unstable();
        assert_eq!(words, sorted, "the saved vocabulary is sorted");

        // Next generate: session 1 is gone (kiwi with it), session 2 is
        // rebuilt with words that sort between and around the old ones,
        // and the rest keep their ids.
        let mut kept = sessions.swap_remove(0);
        kept.new_words = None;
        let second: [(&[&str], &[&str]); 2] = [
            (
                &["zebra", "a\"quote", "banana", "aardvark", "zzz"],
                &["mango"],
            ),
            (&["apple", "zebra", "mango"], &["apple", "title"]),
        ];
        let mut round2 = vec![session_with(second[0].0, second[0].1), kept];
        let (w, vocab) = index_round(vocab, &mut round2);
        assert_eq!(w, naive(&second));
        assert!(vocab.find("kiwi").is_none(), "unused words drop out");
        assert_eq!(vocab.len(), w.len());
        let words: Vec<&str> = (0..vocab.len()).map(|i| vocab.word(i)).collect();
        assert!(
            words.windows(2).all(|p| p[0] < p[1]),
            "still sorted with new words merged in: {words:?}"
        );
        assert!(vocab.find("aardvark").is_some() && vocab.find("zzz").is_some());
    }
}

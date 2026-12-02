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
    file: String,
    /// Per-hour token aggregates, each: `[unix_hour_ts, in, out, cr, cw]`.
    /// Built from real per-message timestamps so the hour histogram
    /// doesn't have to guess where within a session the tokens landed.
    /// Compact array-of-arrays to keep JSON small.
    hourly: Vec<[u64; 5]>,
    /// Count of `ToolUse` invocations by `tool_name`, aggregated across
    /// this session. Powers the dashboard pie chart's `by tool` mode.
    /// Small map — each session touches maybe 5–20 distinct tools.
    tool_counts: FxHashMap<String, u32>,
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
const WEB_CACHE_VERSION: u32 = 1;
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
#[derive(Clone, Serialize, Deserialize)]
struct DerivedSession {
    mtime: u64,
    size: u64,
    words: Vec<String>,
    hourly: Vec<[u64; 5]>,
    tool_counts: FxHashMap<String, u32>,
}

#[derive(Serialize, Deserialize)]
struct DerivedFile {
    version: u32,
    entries: Vec<(u64, DerivedSession)>,
}

struct PerSession {
    path_hash: u64,
    filename: String,
    derived: DerivedSession,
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

fn load_derived(out_dir: &Path) -> FxHashMap<u64, DerivedSession> {
    let Ok(bytes) = fs::read(out_dir.join(DERIVED_NAME)) else {
        return FxHashMap::default();
    };
    let Ok(file) = postcard::from_bytes::<DerivedFile>(&bytes) else {
        return FxHashMap::default();
    };
    if file.version != WEB_CACHE_VERSION {
        return FxHashMap::default();
    }
    file.entries.into_iter().collect()
}

fn save_derived(out_dir: &Path, entries: Vec<(u64, DerivedSession)>) -> std::io::Result<()> {
    let bytes = postcard::to_allocvec(&DerivedFile {
        version: WEB_CACHE_VERSION,
        entries,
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

fn prune_session_files(dir: &Path, keep: &FxHashSet<String>) -> std::io::Result<()> {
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

fn write_session_json(path: &Path, messages: &[parse::Message]) -> std::io::Result<()> {
    let file = fs::File::create(path)?;
    let mut w = BufWriter::new(file);
    serde_json::to_writer(&mut w, messages).map_err(std::io::Error::other)?;
    w.flush()
}

fn derive_from_messages(session: &parse::Session, messages: &[parse::Message]) -> DerivedSession {
    let mut words: FxHashSet<String> = FxHashSet::default();
    for msg in messages {
        match msg.kind {
            MessageKind::User | MessageKind::Assistant | MessageKind::ToolUse => {
                tokenize_into(&msg.content, &mut words);
            }
            _ => {}
        }
    }
    // `summary` is the title the UI shows and never appears in
    // `messages`, so without this a word from a session's visible
    // title couldn't find it.
    if let Some(s) = session.summary.as_deref() {
        tokenize_into(s, &mut words);
    }
    // Whole id, not tokenized: a UUID would split into five hex
    // chunks, none of which a pasted id prefix-matches.
    let _ = words.insert(session.id.to_lowercase());
    let (mtime, size) = session_fingerprint(session);
    DerivedSession {
        mtime,
        size,
        words: words.into_iter().collect(),
        hourly: build_hourly_from(messages),
        tool_counts: build_tool_counts_from(messages),
    }
}

fn load_session_messages(session: &parse::Session) -> Vec<parse::Message> {
    parse::load_messages_for(&session.file_path)
        .or_else(|| parse::parse_session(&session.file_path).map(|s| s.messages))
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

    let derived = load_derived(out_dir);
    let hits = AtomicUsize::new(0);
    let misses = AtomicUsize::new(0);

    // Parallel: reuse a session whose JSONL fingerprint still matches
    // `.derived` + `s/<hash>.json`. A miss loads `.msgs` once, writes
    // the JSON, and derives search words / hourly / tool counts — then
    // drops the messages. This is the only place that touches `.msgs`
    // during web generate.
    let per_session: Vec<std::io::Result<PerSession>> = all_sessions
        .par_iter()
        .map(|session| {
            let hash = path_hash(&session.file_path);
            let filename = session_json_name(&session.file_path);
            let json_path = sessions_dir.join(&filename);
            let (mtime, size) = session_fingerprint(session);
            if let Some(d) = derived.get(&hash) {
                if d.mtime == mtime && d.size == size {
                    if !json_path.is_file() {
                        let messages = load_session_messages(session);
                        write_session_json(&json_path, &messages)?;
                    }
                    let _ = hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(PerSession {
                        path_hash: hash,
                        filename,
                        derived: d.clone(),
                    });
                }
            }
            let _ = misses.fetch_add(1, Ordering::Relaxed);
            let messages = load_session_messages(session);
            write_session_json(&json_path, &messages)?;
            Ok(PerSession {
                path_hash: hash,
                filename,
                derived: derive_from_messages(session, &messages),
            })
        })
        .collect();
    let per_session: Vec<PerSession> = per_session
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()?;

    let keep: FxHashSet<String> = per_session.iter().map(|ps| ps.filename.clone()).collect();
    prune_session_files(&sessions_dir, &keep)?;

    // Build index sequentially. `per_session` is in flat project→session
    // order matching `all_sessions`, so we pop the front of an iterator
    // as we re-walk the projects tree — moves hourly/tool_counts into
    // the IndexSession instead of cloning.
    let mut per_session_iter = per_session.into_iter();
    let mut derived_entries: Vec<(u64, DerivedSession)> = Vec::with_capacity(all_sessions.len());
    let mut per_session_words: Vec<Vec<String>> = Vec::with_capacity(all_sessions.len());
    let index: Vec<IndexProject> = projects
        .iter()
        .map(|project| {
            let idx_sessions: Vec<IndexSession> = project
                .sessions
                .iter()
                .map(|session| {
                    let cost = session.cost;
                    let ps = per_session_iter.next().unwrap_or_else(|| PerSession {
                        path_hash: 0,
                        filename: String::new(),
                        derived: DerivedSession {
                            mtime: 0,
                            size: 0,
                            words: Vec::new(),
                            hourly: Vec::new(),
                            tool_counts: FxHashMap::default(),
                        },
                    });
                    derived_entries.push((ps.path_hash, ps.derived.clone()));
                    per_session_words.push(ps.derived.words);
                    IndexSession {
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
                        cost,
                        cost_input: session.cost_input,
                        cost_output: session.cost_output,
                        cost_cache_read: session.cost_cache_read,
                        cost_cache_create: session.cost_cache_create,
                        file: ps.filename,
                        hourly: ps.derived.hourly,
                        tool_counts: ps.derived.tool_counts,
                    }
                })
                .collect();

            IndexProject {
                name: &project.name,
                sessions: idx_sessions,
            }
        })
        .collect();

    save_derived(out_dir, derived_entries)?;

    // Drain each word list so we move the strings into the posting-list
    // map instead of cloning them. Pre-size to the total element count
    // (overshoots a bit since popular words appear in many sessions, but
    // avoids the rehash cascade of growing from default capacity).
    let total_word_slots: usize = per_session_words.iter().map(Vec::len).sum();
    let mut word_to_sessions: FxHashMap<String, Vec<usize>> =
        FxHashMap::with_capacity_and_hasher(total_word_slots, rustc_hash::FxBuildHasher);
    for (flat_idx, words) in per_session_words.into_iter().enumerate() {
        for word in words {
            word_to_sessions.entry(word).or_default().push(flat_idx);
        }
    }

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
    let mut index_w = BufWriter::new(fs::File::create(&index_path)?);
    serde_json::to_writer(&mut index_w, &index_doc).map_err(std::io::Error::other)?;
    index_w.flush()?;
    drop(index_w);

    #[derive(Serialize)]
    struct SearchIndex {
        w: FxHashMap<String, Vec<usize>>,
    }
    let search_path = out_dir.join("search.json");
    let mut search_w = BufWriter::new(fs::File::create(&search_path)?);
    serde_json::to_writer(
        &mut search_w,
        &SearchIndex {
            w: word_to_sessions,
        },
    )
    .map_err(std::io::Error::other)?;
    search_w.flush()?;
    drop(search_w);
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
        eprintln!("web: {hits} cached, {misses} rebuilt ({:?})", t0.elapsed());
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
        if c.is_alphanumeric() || c == '_' {
            cur.extend(c.to_lowercase());
        } else if !cur.is_empty() {
            keep_term(&mut cur, out);
        }
    }
    if !cur.is_empty() {
        keep_term(&mut cur, out);
    }
}

// Applies the keep-rule then clears the buffer for the next run.
fn keep_term(cur: &mut String, out: &mut FxHashSet<String>) {
    let n = cur.chars().count();
    let has_letter = cur.chars().any(char::is_alphabetic);
    let non_ascii = !cur.is_ascii();
    let keep = if has_letter {
        n >= 3 || (non_ascii && n >= 2)
    } else {
        (2..=6).contains(&n) && cur.chars().all(|c| c.is_ascii_digit())
    };
    if keep {
        let _ = out.insert(std::mem::take(cur));
    } else {
        cur.clear();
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
#[allow(clippy::unwrap_used, clippy::expect_used)]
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
}

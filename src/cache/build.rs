// Sessions → cache tables, and the tables → a `.db` file.
//
// Runs only when a log or a price changed.

use super::load::LoadedCache;
use super::schema::{
    Header, LineEntry, MAGIC, ModelRate, NO_MODEL, NO_TS, SLOT_SECS, SessionEntry, UsageRow,
    VERSION,
};
use crate::source::{ParsedLine, ParsedSession, Rate, Source, SourceFile};
use crate::usage::Tokens;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use std::collections::BTreeSet;
use std::io::{self, Write};
use std::path::Path;

/// The cache's records, as [`super::schema`] lays them out.
#[derive(Default)]
pub struct Tables {
    pub sessions: Vec<SessionEntry>,
    pub lines: Vec<LineEntry>,
    pub usage: Vec<UsageRow>,
    pub rates: Vec<ModelRate>,
    pub models: Vec<String>,
    /// Display names, unique.
    pub projects: Vec<String>,
    pub strings: String,
    pub prices: u64,
}

/// One log for [`build`]: an unchanged one has a row to keep, one parsed
/// whole has its parse, and one that grew has both — the row, and a parse
/// of the lines it gained.
pub struct Input {
    pub file: SourceFile,
    /// Row in the old cache. Copied record by record.
    pub kept: Option<usize>,
    pub parsed: Option<ParsedSession>,
}

/// Build the tables for `inputs`. `old` is the cache [`Input::kept`]
/// refers to; its rates are reused by model name when they were resolved
/// from the current price tables, `prices`.
///
/// The result depends only on the set of logs, not on their order or on
/// which of them were kept.
pub fn build(
    mut inputs: Vec<Input>,
    old: Option<&LoadedCache>,
    source: &dyn Source,
    prices: u64,
) -> Tables {
    // Chronological, so a message copied into several sessions counts in
    // the earliest. Forks and subagents often start in the same second;
    // the path hash settles those.
    inputs.sort_by_key(|i| (started_ts(i, old), i.file.path_hash));

    let mut b = Builder {
        old_models: vec![None; old.map_or(0, |c| c.models.len())],
        ..Builder::default()
    };
    // The history is megabytes of lines: growing into it by doubling
    // costs more than everything else here.
    let gained = |i: &Input| i.parsed.as_ref().map_or(0, |p| p.lines.len());
    let kept = old.map_or(0, |c| c.lines().len());
    b.tables
        .lines
        .reserve_exact(kept + inputs.iter().map(gained).sum::<usize>());
    for input in &inputs {
        b.start_session(&input.file);
        if let (Some(old), Some(row)) = (old, input.kept) {
            b.keep(old, row);
        }
        if let Some(p) = &input.parsed {
            b.append(p);
        }
        b.finish_session();
    }
    let mut tables = b.tables;
    tables.models = b.models.names;
    tables.projects = assign_projects(&mut tables.sessions, &tables.strings, &inputs, source);
    let current = old.filter(|c| c.prices() == prices);
    tables.rates = resolve_rates(&tables.models, current, source);
    tables.usage = usage_rows(&tables.sessions, &tables.lines, &tables.rates);
    tables.prices = prices;
    tables
}

fn started_ts(input: &Input, old: Option<&LoadedCache>) -> i64 {
    let kept = input
        .kept
        .and_then(|row| Some(old?.sessions().get(row)?.started_ts))
        .filter(|&ts| ts != NO_TS);
    kept.or_else(|| input.parsed.as_ref()?.started_ts)
        .unwrap_or(NO_TS)
}

/// Names → dense ids, in first-seen order.
#[derive(Default)]
struct Interner {
    names: Vec<String>,
    ids: FxHashMap<String, u16>,
}

impl Interner {
    /// `u16::MAX` stands for "none", so a full table hands that out
    /// rather than wrapping onto an id already in use.
    fn id(&mut self, name: &str) -> u16 {
        if let Some(&id) = self.ids.get(name) {
            return id;
        }
        let id = u16::try_from(self.names.len()).unwrap_or(u16::MAX);
        if id < u16::MAX {
            self.names.push(name.to_owned());
            let _ = self.ids.insert(name.to_owned(), id);
        }
        id
    }
}

/// Lays sessions out one after another. The last entry of
/// `tables.sessions` is the open one, and its lines run to the end of
/// `tables.lines`.
#[derive(Default)]
struct Builder {
    tables: Tables,
    models: Interner,
    /// The old cache's model ids → new ones, filled in as rows need them.
    old_models: Vec<Option<u16>>,
    /// Working directory of the open session.
    cwd: String,
}

impl Builder {
    fn start_session(&mut self, file: &SourceFile) {
        self.cwd.clear();
        self.tables.sessions.push(SessionEntry {
            path_hash: file.path_hash,
            mtime: file.mtime,
            size: file.size,
            started_ts: NO_TS,
            line_start: self.tables.lines.len() as u32,
            line_count: 0,
            cwd_start: 0,
            cwd_len: 0,
            model_id: NO_MODEL,
            project_id: 0,
            _pad: 0,
            resume_offset: 0,
            resume_tail_hash: 0,
        });
    }

    /// Copy the old cache's session `row` into the open one.
    fn keep(&mut self, old: &LoadedCache, row: usize) {
        let Some(kept) = old.sessions().get(row) else {
            return;
        };
        let mut renumber = |id: u16| {
            let Some(new) = self.old_models.get_mut(usize::from(id)) else {
                return NO_MODEL;
            };
            *new.get_or_insert_with(|| {
                old.models
                    .get(usize::from(id))
                    .map_or(NO_MODEL, |name| self.models.id(name))
            })
        };
        let lines = old.lines().get(kept.lines()).unwrap_or_default();
        self.tables.lines.extend(lines.iter().map(|line| LineEntry {
            model_id: renumber(line.model_id),
            ..*line
        }));
        let model_id = renumber(kept.model_id);
        self.cwd.push_str(old.cwd(kept));
        if let Some(s) = self.tables.sessions.last_mut() {
            s.started_ts = kept.started_ts;
            s.model_id = model_id;
            s.resume_offset = kept.resume_offset;
            s.resume_tail_hash = kept.resume_tail_hash;
        }
    }

    /// Add parsed lines to the open session. The first start time, model
    /// and working directory win.
    fn append(&mut self, p: &ParsedSession) {
        for l in &p.lines {
            self.push_line(l);
        }
        let model_id = p.model.as_deref().map_or(NO_MODEL, |m| self.models.id(m));
        if self.cwd.is_empty() {
            self.cwd.push_str(p.cwd.as_deref().unwrap_or_default());
        }
        let Some(s) = self.tables.sessions.last_mut() else {
            return;
        };
        if s.started_ts == NO_TS {
            s.started_ts = p.started_ts.unwrap_or(NO_TS);
        }
        if s.model_id == NO_MODEL {
            s.model_id = model_id;
        }
        (s.resume_offset, s.resume_tail_hash) =
            p.resume.map_or((0, 0), |r| (r.offset, r.tail_hash));
    }

    /// Consecutive lines with one message id describe a single API call:
    /// Claude Code logs a streamed message once per content block, with
    /// the output count growing as it arrives. They become one entry
    /// holding the largest count per column.
    fn push_line(&mut self, l: &ParsedLine) {
        let id = l.msg_id_hash.unwrap_or(0);
        let start = self
            .tables
            .sessions
            .last()
            .map_or(0, |s| s.line_start as usize);
        let same_call = self
            .tables
            .lines
            .get_mut(start..)
            .and_then(<[LineEntry]>::last_mut)
            .filter(|prev| id != 0 && prev.msg_id_hash == id);
        if let Some(prev) = same_call {
            prev.set_tokens(prev.tokens().max(l.tokens));
            return;
        }
        let mut line = LineEntry {
            msg_id_hash: id,
            ts: l.ts,
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
            model_id: l.model.as_deref().map_or(NO_MODEL, |m| self.models.id(m)),
            _pad: 0,
        };
        line.set_tokens(l.tokens);
        self.tables.lines.push(line);
    }

    fn finish_session(&mut self) {
        let cwd_start = self.tables.strings.len() as u32;
        self.tables.strings.push_str(&self.cwd);
        if let Some(s) = self.tables.sessions.last_mut() {
            s.line_count = self.tables.lines.len() as u32 - s.line_start;
            s.cwd_start = cwd_start;
            s.cwd_len = self.cwd.len() as u32;
        }
    }
}

impl LineEntry {
    fn set_tokens(&mut self, t: Tokens) {
        self.input = clamp(t.input);
        self.output = clamp(t.output);
        self.cache_read = clamp(t.cache_read);
        self.cache_write = clamp(t.cache_write);
        self.cache_write_1h = clamp(t.cache_write_1h);
    }
}

fn clamp(tokens: u64) -> u32 {
    u32::try_from(tokens).unwrap_or(u32::MAX)
}

/// Set every session's `project_id` and return the names those index.
///
/// Sessions are one project when [`Source::project_key`] says so. Its
/// name comes from the working directories they were run in, all of them,
/// so it doesn't depend on which session is newest.
fn assign_projects(
    sessions: &mut [SessionEntry],
    strings: &str,
    inputs: &[Input],
    source: &dyn Source,
) -> Vec<String> {
    let cwd_of = |s: &SessionEntry| {
        let start = s.cwd_start as usize;
        strings
            .get(start..start + s.cwd_len as usize)
            .filter(|c| !c.is_empty())
    };
    let mut keys = Interner::default();
    let mut cwds: Vec<BTreeSet<&str>> = Vec::new();
    let key_ids: Vec<u16> = sessions
        .iter()
        .zip(inputs)
        .map(|(s, input)| {
            let cwd = cwd_of(s);
            let id = keys.id(&source.project_key(&input.file.path, cwd));
            cwds.resize_with(keys.names.len(), BTreeSet::new);
            if let Some(set) = cwds.get_mut(usize::from(id)) {
                set.extend(cwd);
            }
            id
        })
        .collect();

    // Two keys with one name become one project: a name is what reports
    // show and filter by, so it has to identify what it names.
    let mut names = Interner::default();
    let name_ids: Vec<u16> = keys
        .names
        .iter()
        .zip(&cwds)
        .map(|(key, cwds)| names.id(&source.project_name(key, cwds)))
        .collect();
    for (s, key) in sessions.iter_mut().zip(key_ids) {
        s.project_id = name_ids.get(usize::from(key)).copied().unwrap_or(u16::MAX);
    }
    names.names
}

/// Each model's rate, taken from `current` — a cache whose rates are up
/// to date — where it has one. Resolving a model the bundled table lacks
/// parses `prices.json` (megabytes), which a rebuild that only appended
/// rows to known models then avoids.
fn resolve_rates(
    models: &[String],
    current: Option<&LoadedCache>,
    source: &dyn Source,
) -> Vec<ModelRate> {
    let known: FxHashMap<&str, ModelRate> = current
        .map(|c| {
            c.models
                .iter()
                .map(String::as_str)
                .zip(c.rates().iter().copied())
        })
        .into_iter()
        .flatten()
        .collect();
    models
        .iter()
        .map(|m| {
            known
                .get(m.as_str())
                .copied()
                .unwrap_or_else(|| source.rate(m).into())
        })
        .collect()
}

/// Fold calls into [`UsageRow`]s: the one place duplicates and skipped
/// models are dropped.
fn usage_rows(
    sessions: &[SessionEntry],
    lines: &[LineEntry],
    rates: &[ModelRate],
) -> Vec<UsageRow> {
    let skipped: Vec<bool> = rates
        .iter()
        .map(|&r| matches!(Rate::from(r), Rate::Skipped))
        .collect();
    let mut seen: FxHashSet<u64> = FxHashSet::with_capacity_and_hasher(lines.len(), FxBuildHasher);
    let mut rows: Vec<UsageRow> = Vec::new();
    let mut in_session: FxHashMap<(i32, u16), usize> = FxHashMap::default();
    for (session, s) in sessions.iter().enumerate() {
        in_session.clear();
        for line in lines.get(s.lines()).unwrap_or_default() {
            if line.msg_id_hash != 0 && !seen.insert(line.msg_id_hash) {
                continue;
            }
            let model_id = if line.model_id == NO_MODEL {
                s.model_id
            } else {
                line.model_id
            };
            if skipped.get(usize::from(model_id)) == Some(&true) {
                continue;
            }
            let slot = line.ts.div_euclid(SLOT_SECS) as i32;
            // Calls come in time order, so the row wanted is nearly
            // always the last one.
            let at = match rows.last() {
                Some(r)
                    if r.session == session as u32 && r.slot == slot && r.model_id == model_id =>
                {
                    rows.len() - 1
                }
                _ => *in_session.entry((slot, model_id)).or_insert_with(|| {
                    rows.push(UsageRow {
                        session: session as u32,
                        slot,
                        model_id,
                        project_id: s.project_id,
                        calls: 0,
                        input: 0,
                        output: 0,
                        cache_read: 0,
                        cache_write: 0,
                        cache_write_1h: 0,
                        last_ts: line.ts,
                    });
                    rows.len() - 1
                }),
            };
            if let Some(row) = rows.get_mut(at) {
                row.add(line.tokens(), line.ts);
            }
        }
    }
    rows
}

impl UsageRow {
    fn add(&mut self, t: Tokens, ts: i64) {
        self.calls += 1;
        self.input += t.input;
        self.output += t.output;
        self.cache_read += t.cache_read;
        self.cache_write += t.cache_write;
        self.cache_write_1h += t.cache_write_1h;
        self.last_ts = self.last_ts.max(ts);
    }
}

// ── I/O ──

pub fn write_cache(t: &Tables, path: &Path) -> io::Result<()> {
    crate::fsutil::replace_file_with(path, |w| {
        w.write_all(bytemuck::bytes_of(&Header {
            magic: MAGIC,
            version: VERSION,
            num_sessions: t.sessions.len() as u32,
            num_lines: t.lines.len() as u32,
            num_usage: t.usage.len() as u32,
            num_models: t.models.len() as u32,
            num_projects: t.projects.len() as u32,
            _pad: 0,
            prices: t.prices,
        }))?;
        w.write_all(bytemuck::cast_slice(&t.sessions))?;
        w.write_all(bytemuck::cast_slice(&t.lines))?;
        w.write_all(bytemuck::cast_slice(&t.usage))?;
        w.write_all(bytemuck::cast_slice(&t.rates))?;
        write_names(w, &t.models)?;
        write_names(w, &t.projects)?;
        w.write_all(&(t.strings.len() as u32).to_le_bytes())?;
        w.write_all(t.strings.as_bytes())
    })
}

fn write_names(w: &mut dyn Write, names: &[String]) -> io::Result<()> {
    for name in names {
        w.write_all(&(name.len() as u32).to_le_bytes())?;
        w.write_all(name.as_bytes())?;
    }
    Ok(())
}

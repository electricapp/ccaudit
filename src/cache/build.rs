// ParsedSession → on-disk cache buffers.
//
// Runs only on cold-rebuild. The hot path doesn't touch this file.

use super::load::LoadedCache;
use super::schema::{
    Header, LINE_DUPLICATE, LINE_HAS_ID, LineEntry, MAGIC, ModelRate, PreAgg, RATE_SKIP,
    RATE_UNKNOWN, RESUMABLE, SessionEntry, SessionExt, VERSION,
};
use crate::source::{ModelRates, ParsedSession, Pricing, ResolvedRate, Source};
use rustc_hash::FxHashMap;
use std::fs;
use std::io::Write;
use std::path::Path;

pub struct BuiltCache {
    pub sessions: Vec<SessionEntry>,
    pub sessions_ext: Vec<SessionExt>,
    pub lines: Vec<LineEntry>,
    pub models: Vec<String>,
    pub projects: Vec<String>,
    pub strings: Vec<u8>,
    pub ts_unix: Vec<i64>,
    pub preaggs: Vec<PreAgg>,
    /// One per model id, then the no-model rate.
    pub rates: Vec<ModelRate>,
}

/// `rates` in the on-disk form: one record per model id, then the
/// no-model rate.
pub fn rates_to_stored(rates: &ModelRates) -> Vec<ModelRate> {
    let (per_model, unknown) = rates.resolved();
    let record = |p: Pricing, flags: u32| ModelRate {
        input: p.input,
        output: p.output,
        cache_write: p.cache_write,
        cache_write_1h: p.cache_write_1h,
        cache_read: p.cache_read,
        flags,
        _pad: 0,
    };
    per_model
        .iter()
        .map(|r| {
            let mut flags = 0;
            if r.skip {
                flags |= RATE_SKIP;
            }
            if r.unpriced {
                flags |= RATE_UNKNOWN;
            }
            record(r.pricing, flags)
        })
        .chain(std::iter::once(record(unknown, 0)))
        .collect()
}

/// Inverse of [`rates_to_stored`]. `None` unless there is exactly one
/// record per model plus the no-model one.
pub fn rates_from_stored(models: &[String], stored: &[ModelRate]) -> Option<ModelRates> {
    let (per_model, unknown) = resolved_from_stored(models, stored)?;
    Some(ModelRates::from_resolved(models, &per_model, unknown))
}

/// The per-model rates and no-model rate in `stored`, decoded only —
/// unlike [`rates_from_stored`], nothing is noted as unpriced.
pub fn resolved_from_stored(
    models: &[String],
    stored: &[ModelRate],
) -> Option<(Vec<ResolvedRate>, Pricing)> {
    let (last, per_model) = stored.split_last()?;
    if per_model.len() != models.len() {
        return None;
    }
    let pricing = |r: &ModelRate| Pricing {
        input: r.input,
        output: r.output,
        cache_write: r.cache_write,
        cache_write_1h: r.cache_write_1h,
        cache_read: r.cache_read,
    };
    let resolved = per_model
        .iter()
        .map(|r| ResolvedRate {
            pricing: pricing(r),
            skip: r.flags & RATE_SKIP != 0,
            unpriced: r.flags & RATE_UNKNOWN != 0,
        })
        .collect();
    Some((resolved, pricing(last)))
}

/// Build the cache buffers. `prior` holds rates the previous `.db`
/// resolved under the same price tables, reused by model name — see
/// [`ModelRates::build_with_prior`].
/// A session for [`build`]: freshly parsed, or kept as the old cache
/// holds it.
pub enum Input {
    Parsed(ParsedSession),
    /// Row `idx` of the old cache, its log unchanged. Copied across as
    /// rows: turning it back into a `ParsedSession` cost a `String` per
    /// line for the model name, which `build` then hashed to intern
    /// again — most of what a rebuild after one appended turn spent.
    Kept {
        idx: usize,
        path_hash: u64,
        mtime: u64,
        size: u64,
    },
}

/// Assemble the cache from `inputs`. `old` is the cache [`Input::Kept`]
/// rows come from; they are skipped without it.
pub fn build<S: Source + ?Sized>(
    mut inputs: Vec<Input>,
    old: Option<&LoadedCache>,
    source: &S,
    prior: &FxHashMap<String, ResolvedRate>,
) -> BuiltCache {
    // u16::MAX is the "unknown model" / "no project" sentinel, so a table
    // holds at most that many real entries. Past it `len() as u16` wraps
    // onto ids already in use, mispricing every line that referenced them;
    // folding onto the sentinel prices via the provider fallback instead.
    const INTERN_LIMIT: usize = u16::MAX as usize;

    let mut model_table: Vec<String> = Vec::new();
    let mut model_index: FxHashMap<String, u16> = FxHashMap::default();
    let mut intern_model = |s: &str| -> u16 {
        if let Some(&id) = model_index.get(s) {
            return id;
        }
        if model_table.len() >= INTERN_LIMIT {
            return u16::MAX;
        }
        let id = model_table.len() as u16;
        model_table.push(s.to_string());
        let _ = model_index.insert(s.to_string(), id);
        id
    };

    let mut project_table: Vec<String> = Vec::new();
    let mut project_index: FxHashMap<String, u16> = FxHashMap::default();
    let mut intern_project = |s: &str| -> u16 {
        if let Some(&id) = project_index.get(s) {
            return id;
        }
        if project_table.len() >= INTERN_LIMIT {
            return u16::MAX;
        }
        let id = project_table.len() as u16;
        project_table.push(s.to_string());
        let _ = project_index.insert(s.to_string(), id);
        id
    };

    // Sort by started_at so downstream cross-session dedup (here and
    // in live aggregation) can walk sessions chronologically without
    // re-sorting. `i64::MIN` pushes timestamp-less sessions to the front
    // where they incur minimal dedup cost.
    let old_sessions = old.map_or(&[][..], LoadedCache::sessions);
    let started = |input: &Input| match input {
        Input::Parsed(p) => p.started_at.map_or(i64::MIN, |t| t.timestamp()),
        Input::Kept { idx, .. } => old_sessions.get(*idx).map_or(i64::MIN, |s| s.started_ts),
    };
    inputs.sort_by_key(started);
    let total_lines: usize = inputs
        .iter()
        .map(|input| match input {
            Input::Parsed(p) => p.lines.len(),
            Input::Kept { idx, .. } => old_sessions.get(*idx).map_or(0, |s| s.line_count as usize),
        })
        .sum();
    let mut lines: Vec<LineEntry> = Vec::with_capacity(total_lines);
    let mut sessions: Vec<SessionEntry> = Vec::with_capacity(inputs.len());
    let mut sessions_ext: Vec<SessionExt> = Vec::with_capacity(inputs.len());
    let mut strings: Vec<u8> = Vec::new();
    let mut ts_unix: Vec<i64> = Vec::with_capacity(total_lines);

    // Old model / project ids → new, filled in as kept rows meet them:
    // the same first-seen order the names would be interned in, so the
    // tables come out as a rebuild from parsed sessions makes them.
    let mut old_models: Vec<Option<u16>> = vec![None; old.map_or(0, |c| c.models.len())];
    let mut old_projects: Vec<Option<u16>> = vec![None; old.map_or(0, |c| c.projects.len())];
    let push_strings = |strings: &mut Vec<u8>, display_name: &str, session_id: &str| {
        let dn_bytes = display_name.as_bytes();
        let dn_off = strings.len() as u32;
        let dn_len = dn_bytes.len().min(u16::MAX as usize) as u16;
        if let Some(slice) = dn_bytes.get(..dn_len as usize) {
            strings.extend_from_slice(slice);
        }
        let sid_bytes = session_id.as_bytes();
        let sid_off = strings.len() as u32;
        let sid_len = sid_bytes.len().min(u16::MAX as usize) as u16;
        if let Some(slice) = sid_bytes.get(..sid_len as usize) {
            strings.extend_from_slice(slice);
        }
        (dn_off, dn_len, sid_off, sid_len)
    };

    for input in &inputs {
        let line_start = lines.len() as u32;
        match input {
            Input::Parsed(p) => {
                // Bounds both the UTC `day` and the day derived from
                // `ts_unix`, which is what a `--timezone` walk buckets by.
                let max_day = p
                    .lines
                    .iter()
                    .zip(&p.ts_unix)
                    .map(|(l, &ts)| l.day.max(ts.div_euclid(86_400) as i32))
                    .max()
                    .unwrap_or(i32::MIN);
                for l in &p.lines {
                    let model_id = l.model.as_deref().map_or(u16::MAX, &mut intern_model);
                    let (msg_id_hash, flags) = match l.msg_id_hash {
                        Some(h) => (h, LINE_HAS_ID),
                        None => (0, 0u16),
                    };
                    lines.push(LineEntry {
                        msg_id_hash,
                        day: l.day,
                        model_id,
                        flags,
                        input: l.input,
                        output: l.output,
                        cache_read: l.cache_read,
                        cache_create: l.cache_create,
                        cache_create_1h: l.cache_create_1h,
                        _pad: 0,
                    });
                }
                ts_unix.extend_from_slice(&p.ts_unix);

                let session_model_id = p
                    .session_model
                    .as_deref()
                    .map_or(u16::MAX, &mut intern_model);
                // u16::MAX marks "no project" (provider doesn't group
                // sessions); reads in agg/report filter these out via
                // cache.projects.get.
                let project_id = p
                    .project_name
                    .as_deref()
                    .map_or(u16::MAX, &mut intern_project);
                let (dn_off, dn_len, sid_off, sid_len) =
                    push_strings(&mut strings, &p.display_name, &p.session_id);

                sessions.push(SessionEntry {
                    path_hash: p.path_hash,
                    mtime: p.mtime,
                    size: p.size,
                    started_ts: p.started_at.map_or(i64::MIN, |t| t.timestamp()),
                    line_start,
                    line_count: (lines.len() as u32) - line_start,
                    session_model_id,
                    project_id,
                    max_day,
                });
                let (resume_flags, resume_offset, resume_tail_hash) = match p.resume {
                    Some(r) => (r.flags | RESUMABLE, r.offset, r.tail_hash),
                    None => (0, 0, 0),
                };
                sessions_ext.push(SessionExt {
                    display_name_off: dn_off,
                    session_id_off: sid_off,
                    display_name_len: dn_len,
                    session_id_len: sid_len,
                    resume_flags,
                    resume_offset,
                    resume_tail_hash,
                });
            }
            &Input::Kept {
                idx,
                path_hash,
                mtime,
                size,
            } => {
                let Some(old) = old else { continue };
                let (Some(s), Some(ext)) = (old.sessions().get(idx), old.sessions_ext().get(idx))
                else {
                    continue;
                };
                let range = s.line_start as usize..s.line_start as usize + s.line_count as usize;
                let (Some(old_lines), Some(old_ts)) =
                    (old.lines().get(range.clone()), old.ts_unix().get(range))
                else {
                    continue;
                };
                let mut remap_model = |id: u16| -> u16 {
                    match old_models.get_mut(id as usize) {
                        None => u16::MAX,
                        Some(Some(new)) => *new,
                        Some(slot) => {
                            let new = old
                                .models
                                .get(id as usize)
                                .map_or(u16::MAX, |m| intern_model(m));
                            *slot = Some(new);
                            new
                        }
                    }
                };
                for l in old_lines {
                    let mut l = *l;
                    l.model_id = remap_model(l.model_id);
                    // Recomputed for every line below.
                    l.flags &= !LINE_DUPLICATE;
                    lines.push(l);
                }
                ts_unix.extend_from_slice(old_ts);

                let session_model_id = remap_model(s.session_model_id);
                let project_id = match old_projects.get_mut(s.project_id as usize) {
                    None => u16::MAX,
                    Some(Some(new)) => *new,
                    Some(slot) => {
                        let new = old
                            .projects
                            .get(s.project_id as usize)
                            .map_or(u16::MAX, |p| intern_project(p));
                        *slot = Some(new);
                        new
                    }
                };
                let (dn_off, dn_len, sid_off, sid_len) =
                    push_strings(&mut strings, old.display_name(idx), old.session_id(idx));

                sessions.push(SessionEntry {
                    path_hash,
                    mtime,
                    size,
                    started_ts: s.started_ts,
                    line_start,
                    line_count: (lines.len() as u32) - line_start,
                    session_model_id,
                    project_id,
                    max_day: s.max_day,
                });
                sessions_ext.push(SessionExt {
                    display_name_off: dn_off,
                    session_id_off: sid_off,
                    display_name_len: dn_len,
                    session_id_len: sid_len,
                    ..*ext
                });
            }
        }
    }

    // Cross-session dedup: a message checkpointed into several sessions
    // counts once, at its earliest copy. `lines` is laid out session by
    // session in chronological order — the order every aggregation walks
    // — so one pass in index order claims the same copy they would.
    // At most one insert per line, and `with_capacity(n)` reserves enough
    // for `n` inserts without rehashing — so size at the line count, not 2×.
    let mut seen: rustc_hash::FxHashSet<u64> = rustc_hash::FxHashSet::with_capacity_and_hasher(
        lines.len().max(1024),
        rustc_hash::FxBuildHasher,
    );
    for l in &mut lines {
        if l.flags & LINE_HAS_ID != 0 && !seen.insert(l.msg_id_hash) {
            l.flags |= LINE_DUPLICATE;
        }
    }

    // Resolve each model's rate + skip flag once (one LiteLLM lookup per
    // distinct model) rather than rebuilding candidate lists per line.
    let rates = ModelRates::build_with_prior(source, &model_table, prior);
    // Build the pre-aggregated summary — the same dedup and pricing as
    // live aggregate(), done once here so the hot path just sums rows.
    let preaggs = build_preaggs(&sessions, &lines, &rates);

    BuiltCache {
        sessions,
        sessions_ext,
        lines,
        models: model_table,
        projects: project_table,
        strings,
        ts_unix,
        preaggs,
        rates: rates_to_stored(&rates),
    }
}

fn build_preaggs(
    sessions: &[SessionEntry],
    lines: &[LineEntry],
    rates: &ModelRates,
) -> Vec<PreAgg> {
    // Key = (day, model_id, project_id) packed into u64 for FxHashMap.
    let mut bucket: FxHashMap<u64, PreAgg> = FxHashMap::default();

    for sess in sessions {
        let line_range =
            sess.line_start as usize..(sess.line_start as usize + sess.line_count as usize);
        let fallback_model_id = sess.session_model_id;
        let project_id = sess.project_id;

        for line in lines.get(line_range).unwrap_or(&[]) {
            if line.flags & LINE_DUPLICATE != 0 {
                continue;
            }
            let mid = if line.model_id != u16::MAX {
                line.model_id
            } else {
                fallback_model_id
            };
            if rates.skip(mid) {
                continue;
            }
            // Split cost by column so renders can show which token type
            // drove spend without re-pricing at query time. Single
            // pricing primitive shared with per_session_totals + reports.
            let [ci, co, ccw, ccr] = rates.columns(mid, line.tokens());

            let key: u64 =
                (u64::from(line.day as u32) << 32) | (u64::from(mid) << 16) | u64::from(project_id);
            let entry = bucket.entry(key).or_insert(PreAgg {
                day: line.day,
                model_id: mid,
                project_id,
                input: 0,
                output: 0,
                cache_read: 0,
                cache_create: 0,
                cost_input: 0.0,
                cost_output: 0.0,
                cost_cache_read: 0.0,
                cost_cache_create: 0.0,
                line_count: 0,
                cache_create_1h: 0,
            });
            entry.input = entry.input.saturating_add(line.input);
            entry.output = entry.output.saturating_add(line.output);
            entry.cache_read = entry.cache_read.saturating_add(line.cache_read);
            entry.cache_create = entry.cache_create.saturating_add(line.cache_create);
            entry.cache_create_1h = entry.cache_create_1h.saturating_add(line.cache_create_1h);
            entry.cost_input += ci;
            entry.cost_output += co;
            entry.cost_cache_read += ccr;
            entry.cost_cache_create += ccw;
            entry.line_count += 1;
        }
    }

    let mut out: Vec<PreAgg> = bucket.into_values().collect();
    out.sort_by_key(|p| (p.day, p.model_id, p.project_id));
    out
}

// ── I/O ──

pub fn write_cache(b: &BuiltCache, path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Per-process tmp name: two concurrent rebuilds (statusline poll +
    // interactive run) sharing one tmp path would truncate each other
    // mid-write and could rename interleaved bytes into place. The rename
    // stays atomic; last writer wins with a self-consistent file.
    let tmp = path.with_extension(format!("db.tmp.{}", std::process::id()));
    let result = write_cache_to(b, &tmp).and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        // Don't leak the tmp file on a failed write/rename.
        let _ = fs::remove_file(&tmp);
    }
    result
}

// No fsync: the `.db` is derived and rebuildable, and on macOS `sync_all`
// is F_FULLFSYNC — a drive-cache flush that cost ~14 ms on every rebuild,
// including the statusline's one-session-appended path. A torn file after
// a power loss fails `parse_cache_layout`'s magic/version/exact-length
// checks and is rebuilt.
fn write_cache_to(b: &BuiltCache, tmp: &Path) -> std::io::Result<()> {
    // Buffered: the name pools are two small writes per string.
    let mut f = std::io::BufWriter::with_capacity(1 << 16, fs::File::create(tmp)?);

    let header = Header {
        magic: MAGIC,
        version: VERSION,
        num_sessions: b.sessions.len() as u32,
        num_lines: b.lines.len() as u32,
        num_models: b.models.len() as u32,
        num_projects: b.projects.len() as u32,
        num_preaggs: b.preaggs.len() as u32,
        _reserved0: 0,
    };
    f.write_all(bytemuck::bytes_of(&header))?;
    f.write_all(bytemuck::cast_slice(&b.sessions))?;
    f.write_all(bytemuck::cast_slice(&b.sessions_ext))?;
    f.write_all(bytemuck::cast_slice(&b.lines))?;
    f.write_all(bytemuck::cast_slice(&b.ts_unix))?;
    f.write_all(bytemuck::cast_slice(&b.preaggs))?;
    f.write_all(bytemuck::cast_slice(&b.rates))?;
    write_string_vec(&mut f, &b.models)?;
    write_string_vec(&mut f, &b.projects)?;
    let slen: u32 = b.strings.len() as u32;
    f.write_all(&slen.to_le_bytes())?;
    f.write_all(&b.strings)?;
    f.flush()
}

fn write_string_vec(f: &mut impl Write, v: &[String]) -> std::io::Result<()> {
    let count: u32 = v.len() as u32;
    f.write_all(&count.to_le_bytes())?;
    for s in v {
        let bytes = s.as_bytes();
        let len: u16 = bytes.len().min(u16::MAX as usize) as u16;
        f.write_all(&len.to_le_bytes())?;
        if let Some(slice) = bytes.get(..len as usize) {
            f.write_all(slice)?;
        }
    }
    Ok(())
}

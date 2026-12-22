// Usage rows → the rows of a report.

use super::load::LoadedCache;
use super::schema::UsageRow;
use crate::source::{Rate, Source, day_to_date};
use crate::tz::Zone;
use crate::usage::{Cost, ModelUsage, Usage};
use rustc_hash::FxHashMap;
use std::collections::BTreeSet;

/// A provider and its cache.
pub type SourceCache = (&'static dyn Source, LoadedCache);

/// How a report groups its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bucket {
    Day,
    /// Monday-anchored calendar weeks.
    Week,
    Month,
    /// One row per project, as ccusage's `session` report has it.
    Session,
    /// 5-hour billing windows.
    Block,
}

/// Length of a billing block in seconds.
pub const BLOCK_SECS: i64 = 5 * 3600;

/// Monday-anchored week index of a day since the epoch. 1970-01-01 was a
/// Thursday, hence the 3.
pub const fn week_index(day: i32) -> i64 {
    (day as i64 + 3).div_euclid(7)
}

/// Inverse of [`week_index`]: the day of that week's Monday.
pub const fn week_start_day(index: i64) -> i32 {
    (index * 7 - 3) as i32
}

/// What to split each bucket's row by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SplitBy {
    #[default]
    Nothing,
    Model,
    Agent,
}

/// The part of its bucket a row covers.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum Split {
    Whole,
    /// Index into [`Rollup::models`].
    Model(u16),
    /// Index into [`Rollup::agents`].
    Agent(u16),
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct RowKey {
    /// Day, week or month number, project index, or block start.
    pub bucket: i64,
    pub split: Split,
}

/// Which usage a report covers.
#[derive(Clone, Copy, Debug)]
pub struct Filter<'a> {
    /// First and last local day, inclusive.
    pub since: Option<i32>,
    pub until: Option<i32>,
    /// A project's full name; see [`resolve_project`].
    pub project: Option<&'a str>,
    pub zone: &'a Zone,
}

/// A set of small ids.
#[derive(Clone, Default, Debug)]
pub struct IdSet(Vec<u64>);

impl IdSet {
    pub fn insert(&mut self, id: u16) {
        let word = usize::from(id) / 64;
        if self.0.len() <= word {
            self.0.resize(word + 1, 0);
        }
        if let Some(w) = self.0.get_mut(word) {
            *w |= 1 << (id % 64);
        }
    }

    /// The ids, ascending.
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(word, &bits)| {
            (0..64)
                .filter(move |b| bits >> b & 1 == 1)
                .map(move |b| word * 64 + b)
        })
    }
}

#[derive(Clone, Default, Debug)]
pub struct Row {
    pub usage: Usage,
    pub models: IdSet,
    pub projects: IdSet,
    /// Some of `usage` bills at $0 for want of a price.
    pub unpriced: bool,
}

pub struct ModelName {
    /// As the logs have it.
    pub raw: String,
    /// As reports show it.
    pub short: String,
}

/// A report's rows, with the names their ids stand for.
///
/// Every id in it indexes its own tables, so rows from several providers
/// can share one: each provider's ids are translated on the way in.
#[derive(Default)]
pub struct Rollup {
    pub rows: FxHashMap<RowKey, Row>,
    pub models: Vec<ModelName>,
    pub projects: Vec<String>,
    pub agents: Vec<&'static str>,
    /// Raw names of models in `rows` that bill at $0 for want of a price.
    pub unpriced: BTreeSet<String>,
}

/// Sum the usage of every cache that `filter` admits.
pub fn aggregate(
    caches: &[SourceCache],
    bucket: Bucket,
    split: SplitBy,
    filter: &Filter<'_>,
) -> Rollup {
    let mut out = Rollup::default();
    for (source, cache) in caches {
        out.add(*source, cache, bucket, split, filter);
    }
    out
}

impl Rollup {
    fn add(
        &mut self,
        source: &dyn Source,
        cache: &LoadedCache,
        bucket: Bucket,
        split: SplitBy,
        filter: &Filter<'_>,
    ) {
        let only = match filter.project {
            None => None,
            Some(name) => match cache.projects.iter().position(|p| p == name) {
                None => return,
                found => found,
            },
        };
        let model_ids: Vec<u16> = cache
            .models
            .iter()
            .map(|m| self.model_id(source, m))
            .collect();
        let project_ids: Vec<u16> = cache.projects.iter().map(|p| self.project_id(p)).collect();
        let agent = self.agents.len() as u16;
        self.agents.push(source.display_name());

        for r in cache.usage() {
            if only.is_some_and(|p| p != usize::from(r.project_id)) {
                continue;
            }
            let ts = r.start_ts();
            let local = filter.zone.local_ts(ts);
            let day = local.div_euclid(86_400) as i32;
            if filter.since.is_some_and(|d| day < d) || filter.until.is_some_and(|d| day > d) {
                continue;
            }
            let model = translate(&model_ids, r.model_id);
            let project = translate(&project_ids, r.project_id);
            let key = RowKey {
                bucket: match bucket {
                    Bucket::Day => i64::from(day),
                    Bucket::Week => week_index(day),
                    Bucket::Month => month_index(day),
                    Bucket::Session => i64::from(project),
                    // Aligned to the local clock, kept as the UTC start.
                    Bucket::Block => ts - local.rem_euclid(BLOCK_SECS),
                },
                split: match split {
                    SplitBy::Nothing => Split::Whole,
                    SplitBy::Model => Split::Model(model),
                    SplitBy::Agent => Split::Agent(agent),
                },
            };
            let row = self.rows.entry(key).or_default();
            row.usage += cache.price(r);
            row.projects.insert(project);
            let unpriced = cache.is_unpriced(r);
            row.unpriced |= unpriced;
            if let Some(name) = self.models.get(usize::from(model)) {
                row.models.insert(model);
                if unpriced && !self.unpriced.contains(&name.raw) {
                    let _ = self.unpriced.insert(name.raw.clone());
                }
            }
        }
    }

    fn model_id(&mut self, source: &dyn Source, raw: &str) -> u16 {
        position_or_push(
            &mut self.models,
            |m| m.raw == raw,
            || ModelName {
                raw: raw.to_owned(),
                short: source.normalize_model(raw).into_owned(),
            },
        )
    }

    fn project_id(&mut self, name: &str) -> u16 {
        position_or_push(&mut self.projects, |p| p == name, || name.to_owned())
    }

    /// The name of the model a row was split out for.
    pub fn split_model(&self, split: Split) -> Option<&ModelName> {
        match split {
            Split::Model(id) => self.models.get(usize::from(id)),
            _ => None,
        }
    }

    /// The provider a row was split out for.
    pub fn split_agent(&self, split: Split) -> Option<&'static str> {
        match split {
            Split::Agent(id) => self.agents.get(usize::from(id)).copied(),
            _ => None,
        }
    }
}

/// `id` in the rollup's tables; an id with no name keeps standing for
/// none.
fn translate(ids: &[u16], id: u16) -> u16 {
    ids.get(usize::from(id)).copied().unwrap_or(u16::MAX)
}

fn position_or_push<T>(
    table: &mut Vec<T>,
    same: impl Fn(&T) -> bool,
    new: impl FnOnce() -> T,
) -> u16 {
    let at = table.iter().position(same).unwrap_or_else(|| {
        table.push(new());
        table.len() - 1
    });
    u16::try_from(at).unwrap_or(u16::MAX)
}

/// Months since year 0.
fn month_index(day: i32) -> i64 {
    use chrono::Datelike as _;
    let d = day_to_date(day);
    i64::from(d.year()) * 12 + i64::from(d.month0())
}

impl LoadedCache {
    /// `row` with its cost.
    pub fn price(&self, row: &UsageRow) -> Usage {
        let tokens = row.tokens();
        let cost = match self.rate(row) {
            Rate::Priced(p) => p.cost(tokens),
            Rate::Unpriced | Rate::Skipped => Cost::default(),
        };
        Usage {
            tokens,
            cost,
            calls: u64::from(row.calls),
            last_ts: row.last_ts,
        }
    }

    /// A call that names no model has no price either.
    fn rate(&self, row: &UsageRow) -> Rate {
        self.rates()
            .get(usize::from(row.model_id))
            .map_or(Rate::Unpriced, |&r| r.into())
    }

    fn is_unpriced(&self, row: &UsageRow) -> bool {
        matches!(self.rate(row), Rate::Unpriced)
    }

    /// Usage of the session at `index` by model, largest cost first.
    pub fn session_usage(&self, index: usize, source: &dyn Source) -> Vec<ModelUsage> {
        let mut out: Vec<ModelUsage> = Vec::new();
        for r in self.usage_of(index) {
            let raw = self
                .models
                .get(usize::from(r.model_id))
                .map_or("", String::as_str);
            let model = source.normalize_model(raw);
            let at = out
                .iter()
                .position(|m| m.model == model)
                .unwrap_or_else(|| {
                    out.push(ModelUsage {
                        model: model.into_owned(),
                        usage: Usage::default(),
                    });
                    out.len() - 1
                });
            if let Some(m) = out.get_mut(at) {
                m.usage += self.price(r);
            }
        }
        out.sort_by(|a, b| b.usage.cost.total().total_cmp(&a.usage.cost.total()));
        out
    }
}

/// Why `--project` named no single project.
#[derive(Debug, PartialEq, Eq)]
pub enum ProjectError {
    Unknown,
    /// A short label that several projects share.
    Ambiguous(Vec<String>),
}

/// The full name of the project `wanted` refers to: a full name itself,
/// or the short label the `session` report prints.
pub fn resolve_project(caches: &[SourceCache], wanted: &str) -> Result<String, ProjectError> {
    let names: BTreeSet<&str> = caches
        .iter()
        .flat_map(|(_, c)| c.projects.iter().map(String::as_str))
        .collect();
    if names.contains(wanted) {
        return Ok(wanted.to_owned());
    }
    let mut matches: Vec<String> = names
        .into_iter()
        .filter(|n| crate::report::fmt::ccusage_stem(n) == wanted)
        .map(str::to_owned)
        .collect();
    match matches.len() {
        0 => Err(ProjectError::Unknown),
        1 => Ok(matches.remove(0)),
        _ => Err(ProjectError::Ambiguous(matches)),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use chrono::{Datelike as _, NaiveDate, Weekday};

    fn day_of(y: i32, m: u32, d: u32) -> i32 {
        let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        (NaiveDate::from_ymd_opt(y, m, d).unwrap() - epoch).num_days() as i32
    }

    #[test]
    fn weeks_run_monday_to_sunday() {
        let (mon, sun, next) = (day_of(2026, 6, 1), day_of(2026, 6, 7), day_of(2026, 6, 8));
        assert_eq!(week_index(mon), week_index(sun));
        assert_ne!(week_index(sun), week_index(next));
        for day in mon..next {
            let start = week_start_day(week_index(day));
            assert_eq!(start, mon);
            assert_eq!(day_to_date(start).weekday(), Weekday::Mon);
        }
    }

    #[test]
    fn id_sets_hold_ids_past_the_first_word() {
        let mut s = IdSet::default();
        for id in [200, 3, 64, 3, 63] {
            s.insert(id);
        }
        assert_eq!(s.iter().collect::<Vec<_>>(), [3, 63, 64, 200]);
    }
}

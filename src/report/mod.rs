// Report renderers (provider-agnostic).
//
// Sum the caches into a rollup, put its rows in order, and print them as
// a table, TSV, JSON or a status line.

mod carbon;
pub mod fmt;
mod json;
mod statusline;
mod table;

pub use crate::cache::SourceCache;
use crate::cache::{BLOCK_SECS, Bucket, Filter, Rollup, Row, RowKey, SplitBy, aggregate};
use crate::cli::{Cmd, Options, Order};
use crate::usage::Usage;
use rustc_hash::FxHashMap;

/// Render the requested report to stdout.
///
/// The `Err` carries the stdout write failure — callers decide policy
/// (a broken pipe is a normal way for `| head` to end; anything else
/// deserves a nonzero exit instead of reporting success with no data).
pub fn render(caches: &[SourceCache], opts: &Options) -> std::io::Result<()> {
    if opts.cmd == Cmd::Statusline {
        return statusline::print(caches, opts);
    }
    let report = Report::new(caches, opts);
    if opts.json {
        return json::print(&report, opts);
    }
    if opts.plain {
        table::print_plain(&report, opts)?;
    } else {
        table::print(&report, opts, &title(caches, opts))?;
    }
    // After the report, so the note lands under the numbers it qualifies.
    // JSON carries the same list as a field.
    warn_about_unpriced_models(&report.rollup, opts);
    Ok(())
}

fn title(caches: &[SourceCache], opts: &Options) -> String {
    let name = match caches {
        [(source, _)] => source.display_name(),
        _ => "All providers",
    };
    fmt::title_for(opts, name)
}

pub fn filter(opts: &Options) -> Filter<'_> {
    Filter {
        since: opts.since,
        until: opts.until,
        project: opts.project.as_deref(),
        zone: &opts.zone,
    }
}

/// A rollup ready to print.
struct Report {
    bucket: Bucket,
    rollup: Rollup,
    /// Rows to print, in order. A bucket's rows are consecutive.
    keys: Vec<RowKey>,
    /// Each project's label, by project id.
    labels: Vec<String>,
}

impl Report {
    fn new(caches: &[SourceCache], opts: &Options) -> Self {
        let bucket = match opts.cmd {
            Cmd::Weekly => Bucket::Week,
            Cmd::Monthly => Bucket::Month,
            Cmd::Session => Bucket::Session,
            Cmd::Blocks => Bucket::Block,
            _ => Bucket::Day,
        };
        let split = if opts.by_agent {
            SplitBy::Agent
        } else if opts.breakdown {
            SplitBy::Model
        } else {
            SplitBy::Nothing
        };
        let mut rollup = aggregate(caches, bucket, split, &filter(opts));
        let now = chrono::Utc::now().timestamp();
        if opts.blocks_active || opts.blocks_live {
            rollup.rows.retain(|k, _| is_active_block(k.bucket, now));
        } else if opts.blocks_recent {
            const RECENT: i64 = 3 * 86_400;
            rollup.rows.retain(|k, _| k.bucket >= now - RECENT);
        }
        Self {
            bucket,
            keys: ordered_keys(&rollup, bucket, opts.tail, opts.order),
            labels: fmt::project_labels(&rollup.projects),
            rollup,
        }
    }

    fn rows(&self) -> impl Iterator<Item = (RowKey, &Row)> {
        self.keys
            .iter()
            .filter_map(|k| Some((*k, self.rollup.rows.get(k)?)))
    }

    fn total(&self) -> Usage {
        let mut total = Usage::default();
        for (_, row) in self.rows() {
            total += row.usage;
        }
        total
    }

    fn label(&self, key: RowKey, opts: &Options) -> String {
        fmt::label_for(self.bucket, key.bucket, &self.labels, opts)
    }

    fn is_active(&self, key: RowKey, now: i64) -> bool {
        self.bucket == Bucket::Block && is_active_block(key.bucket, now)
    }

    /// Each block's cost as a percentage of `--cost-limit`: the whole
    /// block's, however many rows it is split into. Empty without one.
    fn limit_pct(&self, opts: &Options) -> FxHashMap<i64, f64> {
        let mut pct = FxHashMap::default();
        if let Some(limit) = opts.cost_limit.filter(|_| self.bucket == Bucket::Block) {
            for (key, row) in self.rows() {
                *pct.entry(key.bucket).or_insert(0.0) += 100.0 * row.usage.cost.total() / limit;
            }
        }
        pct
    }
}

const fn is_active_block(start: i64, now: i64) -> bool {
    start <= now && now < start + BLOCK_SECS
}

/// The rollup's rows in print order, `tail` keeping only the most recent
/// buckets. Buckets run oldest to newest, and projects by last activity,
/// newest first; `order` overrides either.
fn ordered_keys(
    rollup: &Rollup,
    bucket: Bucket,
    tail: Option<u32>,
    order: Option<Order>,
) -> Vec<RowKey> {
    let mut recency: FxHashMap<i64, i64> = FxHashMap::default();
    for (key, row) in &rollup.rows {
        let at = match bucket {
            Bucket::Session => row.usage.last_ts,
            _ => key.bucket,
        };
        let latest = recency.entry(key.bucket).or_insert(at);
        *latest = at.max(*latest);
    }
    let mut buckets: Vec<(i64, i64)> = recency.into_iter().map(|(b, at)| (at, b)).collect();
    buckets.sort_unstable();
    if let Some(n) = tail {
        let _ = buckets.drain(..buckets.len().saturating_sub(n as usize));
    }
    let default = match bucket {
        Bucket::Session => Order::Desc,
        _ => Order::Asc,
    };
    if order.unwrap_or(default) == Order::Desc {
        buckets.reverse();
    }
    let place: FxHashMap<i64, usize> = buckets
        .iter()
        .enumerate()
        .map(|(i, &(_, b))| (b, i))
        .collect();
    let mut keys: Vec<(usize, RowKey)> = rollup
        .rows
        .keys()
        .filter_map(|k| Some((*place.get(&k.bucket)?, *k)))
        .collect();
    keys.sort_unstable();
    keys.into_iter().map(|(_, k)| k).collect()
}

/// Name every model in the report that no table prices. stderr only — a
/// report piped into `awk` must not grow a prose line.
#[allow(clippy::print_stderr)]
fn warn_about_unpriced_models(rollup: &Rollup, opts: &Options) {
    if opts.quiet || opts.no_cost || rollup.unpriced.is_empty() {
        return;
    }
    let names: Vec<&str> = rollup.unpriced.iter().map(String::as_str).collect();
    let noun = if names.len() == 1 { "model" } else { "models" };
    eprintln!(
        "note: no price for {} {noun} — billed at $0, so the totals above are low: {}",
        names.len(),
        names.join(", ")
    );
    eprintln!("A networked run fetches LiteLLM for these; `--offline` leaves them at $0.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::Split;

    /// `(bucket, model, last_ts)` rows.
    fn rollup(rows: &[(i64, u16, i64)]) -> Rollup {
        let mut r = Rollup::default();
        for &(bucket, model, last_ts) in rows {
            let key = RowKey {
                bucket,
                split: Split::Model(model),
            };
            r.rows.entry(key).or_default().usage.last_ts = last_ts;
        }
        r
    }

    fn order(r: &Rollup, bucket: Bucket, tail: Option<u32>, order: Option<Order>) -> Vec<i64> {
        ordered_keys(r, bucket, tail, order)
            .iter()
            .map(|k| k.bucket)
            .collect()
    }

    #[test]
    fn a_projects_rows_stay_together() {
        // Project 1's two models were last used either side of project 2.
        let r = rollup(&[(1, 0, 100), (1, 1, 300), (2, 0, 200)]);
        assert_eq!(order(&r, Bucket::Session, None, None), [1, 1, 2]);
        assert_eq!(order(&r, Bucket::Session, Some(1), None), [1, 1]);
        assert_eq!(
            order(&r, Bucket::Session, None, Some(Order::Asc)),
            [2, 1, 1]
        );
    }

    #[test]
    fn tail_keeps_the_latest_days_in_either_order() {
        let r = rollup(&[(10, 0, 0), (11, 0, 0), (11, 1, 0), (12, 0, 0)]);
        assert_eq!(order(&r, Bucket::Day, Some(2), None), [11, 11, 12]);
        assert_eq!(
            order(&r, Bucket::Day, Some(2), Some(Order::Desc)),
            [12, 11, 11]
        );
        assert_eq!(order(&r, Bucket::Day, Some(0), None), [0; 0]);
    }
}

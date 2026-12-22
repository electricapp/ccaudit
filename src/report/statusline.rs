// One-line status bar output: today's cost and tokens, and the cost of
// the active 5-hour block. A `+` after a cost says that some of what it
// covers has no known price.

use super::fmt::{dim, format_cost, format_number, reset, yellow};
use crate::cache::{Bucket, Filter, Row, SourceCache, SplitBy, aggregate};
use crate::cli::Options;
use std::io::Write as _;

pub fn print(caches: &[SourceCache], opts: &Options) -> std::io::Result<()> {
    let now = chrono::Utc::now().timestamp();
    let today = opts.zone.day_of(now);
    // A block can have started yesterday, but no earlier.
    let filter = Filter {
        since: Some(today - 1),
        ..super::filter(opts)
    };
    let pick = |bucket, wanted: &dyn Fn(i64) -> bool| -> Row {
        aggregate(caches, bucket, SplitBy::Nothing, &filter)
            .rows
            .into_iter()
            .find(|(key, _)| wanted(key.bucket))
            .map(|(_, row)| row)
            .unwrap_or_default()
    };
    let day = pick(Bucket::Day, &|d| d == i64::from(today));
    let block = pick(Bucket::Block, &|start| super::is_active_block(start, now));
    let cost = |row: &Row| {
        let more = if row.unpriced { "+" } else { "" };
        format_cost(row.usage.cost.total()) + more
    };

    writeln!(
        std::io::stdout().lock(),
        "{dim}today{reset} {} tok {yellow}{}{reset} · {dim}5h{reset} {yellow}{}{reset}",
        format_number(day.usage.tokens.total()),
        cost(&day),
        cost(&block),
        dim = dim(),
        yellow = yellow(),
        reset = reset(),
    )
}

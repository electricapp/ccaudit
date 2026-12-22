// One-line status bar output: today's cost and tokens, and the cost of
// the active 5-hour block.

use super::fmt::{dim, format_cost, format_number, reset, yellow};
use crate::cache::{Bucket, Filter, SourceCache, SplitBy, aggregate};
use crate::cli::Options;
use crate::usage::Usage;
use std::io::Write as _;

pub fn print(caches: &[SourceCache], opts: &Options) -> std::io::Result<()> {
    let now = chrono::Utc::now().timestamp();
    let today = opts.zone.day_of(now);
    // A block can have started yesterday, but no earlier.
    let filter = Filter {
        since: Some(today - 1),
        ..super::filter(opts)
    };
    let sum = |bucket, wanted: &dyn Fn(i64) -> bool| {
        let mut total = Usage::default();
        for (key, row) in aggregate(caches, bucket, SplitBy::Nothing, &filter).rows {
            if wanted(key.bucket) {
                total += row.usage;
            }
        }
        total
    };
    let day = sum(Bucket::Day, &|d| d == i64::from(today));
    let block = sum(Bucket::Block, &|start| super::is_active_block(start, now));

    writeln!(
        std::io::stdout().lock(),
        "{dim}today{reset} {} tok {yellow}{}{reset} · {dim}5h{reset} {yellow}{}{reset}",
        format_number(day.tokens.total()),
        format_cost(day.cost.total()),
        format_cost(block.cost.total()),
        dim = dim(),
        yellow = yellow(),
        reset = reset(),
    )
}

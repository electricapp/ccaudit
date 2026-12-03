// Provider-agnostic cache + aggregation. Every file in this module is
// free of branches on which `Source` produced the data — they just
// consume canonical `ParsedSession`s from source::Source::parse_file.

mod agg;
mod build;
mod load;
mod notice;
mod schema;
mod union;

pub use agg::{
    BLOCK_SECS, BreakdownKey, Bucket, BucketKey, BucketUsage, FilterOpts, ProjectFilter,
    SessionTotals, aggregate, per_session_totals, resolve_project_filter, week_start_day,
};
pub use load::{LoadedCache, load};
pub use notice::{announce_indexing, set_indexing_notice};
pub use union::{Merged, aggregate_all};

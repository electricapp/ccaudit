// Provider-agnostic cache and aggregation: canonical sessions in, sums
// out. Nothing here asks which provider the data came from.

mod agg;
mod build;
mod load;
mod notice;
mod schema;

pub use agg::{
    BLOCK_SECS, Bucket, Filter, IdSet, ProjectError, Rollup, Row, RowKey, SourceCache, Split,
    SplitBy, aggregate, resolve_project, week_start_day,
};
pub use load::{LoadedCache, load, load_all};
pub use notice::{announce_indexing, set_indexing_notice};

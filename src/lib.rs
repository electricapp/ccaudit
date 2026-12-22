// Library facade for ccaudit. The binary (`src/main.rs`) and the
// `benches/bench.rs` benchmark (run via `cargo bench`) both consume the
// modules through this crate so internal paths stay one source of truth.
//
// Nothing here adds or hides API surface — the facade only exposes the
// module tree to the binary and benches.

pub mod cache;
pub mod cli;
pub mod config;
mod fsutil;
pub mod keymap;
pub mod parse;
pub mod report;
pub mod source;
pub mod style;
pub mod tz;
pub mod usage;

#[cfg(feature = "tui")]
pub mod search;
#[cfg(feature = "tui")]
#[allow(clippy::indexing_slicing)]
pub mod ui;

#[cfg(feature = "web")]
pub mod serve;
#[cfg(feature = "web")]
#[allow(clippy::indexing_slicing)]
pub mod web;

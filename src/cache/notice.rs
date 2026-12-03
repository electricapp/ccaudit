// The one stderr line a long parse prints, so it doesn't read as a hang.
//
// Off unless the binary turns it on: it decides whether stderr is a
// person's terminal and whether the command wants quiet, which library
// callers (benches, tests) don't.

use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);
static SHOWN: AtomicBool = AtomicBool::new(false);

/// Below this much to parse, the work finishes about as soon as a notice
/// could be read — a quarter second or so at measured throughput.
const MIN_BYTES: u64 = 256 << 20;

/// Turn the notice on or off for this process.
pub fn set_indexing_notice(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Say that `files` logs totalling `bytes` are about to be parsed whole,
/// when that is enough to notice and nothing has said so yet this run.
#[allow(clippy::print_stderr)]
pub fn announce_indexing(files: usize, bytes: u64) {
    if bytes < MIN_BYTES || !ENABLED.load(Ordering::Relaxed) || SHOWN.swap(true, Ordering::Relaxed)
    {
        return;
    }
    let noun = if files == 1 { "log" } else { "logs" };
    eprintln!("indexing {files} session {noun} ({})…", fmt_size(bytes));
}

fn fmt_size(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    if bytes >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB as f64)
    } else {
        format!("{} MB", bytes >> 20)
    }
}

#[cfg(test)]
mod tests {
    use super::fmt_size;

    #[test]
    fn sizes_read_in_mb_then_gb() {
        assert_eq!(fmt_size(300 << 20), "300 MB");
        assert_eq!(fmt_size(5_300_000_000), "4.9 GB");
    }
}

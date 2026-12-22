// Box-drawing table renderer for daily/monthly/session/blocks.

use super::Report;
use super::fmt::{
    COMPACT, LIMIT_CELL_WIDTH, NORMAL, Widths, format_cost, format_limit_cell, limit_color,
    write_cost, write_number, write_title,
};
use crate::cache::{Bucket, IdSet, Rollup, Row as Usages, Split};
use crate::cli::Options;
use crate::usage::{Cost, Usage};
use std::io::Write;

pub fn print(report: &Report, opts: &Options, title: &str) -> std::io::Result<()> {
    let bucket = report.bucket;
    let limit_hdr = opts
        .cost_limit
        .map(|c| format!("Limit ({})", format_cost(c)))
        .unwrap_or_default();
    let w = &widths(bucket, opts, &limit_hdr);
    let mut buf = String::with_capacity(16_384);
    write_title(&mut buf, title);

    let top_hline = build_hline(w, '┌', '┬', '┐');
    let mid_hline = build_hline(w, '├', '┼', '┤');
    let bot_hline = build_hline(w, '└', '┴', '┘');

    buf.push_str(&top_hline);
    write_row(
        &mut buf,
        w,
        &Row {
            label: match bucket {
                Bucket::Day => "Date",
                Bucket::Week => "Week",
                Bucket::Month => "Month",
                Bucket::Session => "Session",
                Bucket::Block => "Block Start",
            },
            extra: if opts.instances { "Projects" } else { "Models" },
            nums: [
                "Input",
                "Output",
                "Cache Create",
                "Cache Read",
                "Total Tokens",
                "Cost (USD)",
            ],
            tail: "Last Activity",
            limit: &limit_hdr,
            ..Row::default()
        },
    );
    buf.push_str(&mid_hline);

    let limit_pct = report.limit_pct(opts);
    let now = chrono::Utc::now().timestamp();
    // Reused across rows, so a cell allocates only when it outgrows the
    // widest one so far.
    let mut cells: [String; 6] = Default::default();
    let mut prev_bucket: Option<i64> = None;

    for (key, row) in report.rows() {
        // The rows of one bucket print its label, last activity and limit
        // once, on the first.
        let first_of_bucket = prev_bucket != Some(key.bucket);
        if first_of_bucket && prev_bucket.is_some() {
            buf.push_str(&mid_hline);
        }
        prev_bucket = Some(key.bucket);

        let names = second_column(&report.rollup, key.split, row, opts);
        let mut names = names.iter().map(|n| format!("- {n}"));
        let pct = limit_pct
            .get(&key.bucket)
            .copied()
            .filter(|_| first_of_bucket);
        let highlight = report.is_active(key, now);
        fill_cells(&mut cells, &row.usage);
        write_row(
            &mut buf,
            w,
            &Row {
                label: &if first_of_bucket {
                    report.label(key, opts)
                } else {
                    String::new()
                },
                extra: &names.next().unwrap_or_default(),
                nums: cells.each_ref().map(String::as_str),
                tail: &if first_of_bucket && bucket == Bucket::Session {
                    last_activity(row.usage.last_ts, opts)
                } else {
                    String::new()
                },
                limit: &pct.map(format_limit_cell).unwrap_or_default(),
                limit_color: pct.map(limit_color),
                highlight,
            },
        );
        for name in names {
            write_row(
                &mut buf,
                w,
                &Row {
                    extra: &name,
                    highlight,
                    ..Row::default()
                },
            );
        }
    }

    let total = report.total();
    buf.push_str(&mid_hline);
    fill_cells(&mut cells, &total);
    write_summary(
        &mut buf,
        w,
        super::fmt::yellow(),
        "Total",
        cells.each_ref().map(String::as_str),
    );
    // The whole row is dollars, so `--no-cost` drops it rather than
    // blanking its cells.
    if !opts.no_cost {
        buf.push_str(&mid_hline);
        fill_prices(&mut cells, total.cost);
        write_summary(
            &mut buf,
            w,
            super::fmt::dim(),
            "Total Prices",
            cells.each_ref().map(String::as_str),
        );
    }
    buf.push_str(&bot_hline);

    if opts.carbon {
        // As wide as the table, whose border line ends in a newline.
        let box_width = top_hline.chars().count().saturating_sub(1);
        super::carbon::write_footer(&mut buf, &super::carbon::compute(total.tokens), box_width);
    }
    std::io::stdout().lock().write_all(buf.as_bytes())
}

/// Column widths for `bucket`; a column at zero is left out.
fn widths(bucket: Bucket, opts: &Options, limit_hdr: &str) -> Widths {
    let base = if opts.compact { &COMPACT } else { &NORMAL };
    let limited = bucket == Bucket::Block && opts.cost_limit.is_some();
    Widths {
        label: match bucket {
            Bucket::Day | Bucket::Week => base.label.max(10),
            Bucket::Month => base.label.max(7),
            Bucket::Session if opts.compact => 18,
            Bucket::Session => 22,
            Bucket::Block => 16,
        },
        // Fits its header; dates are shorter.
        last_activity: if bucket == Bucket::Session { 13 } else { 0 },
        // The header names the cap, which can outgrow the bar.
        limit: if limited {
            LIMIT_CELL_WIDTH.max(limit_hdr.chars().count())
        } else {
            0
        },
        cost: if opts.no_cost { 0 } else { base.cost },
        ..*base
    }
}

/// What the second column lists for a row: its projects under
/// `--instances`, the model or provider it was split out for, or else its
/// models.
fn second_column<'a>(
    rollup: &'a Rollup,
    split: Split,
    row: &Usages,
    opts: &Options,
) -> Vec<&'a str> {
    if opts.instances {
        return names(&row.projects, &rollup.projects, |p| p.as_str());
    }
    match split {
        Split::Whole => names(&row.models, &rollup.models, |m| m.short.as_str()),
        Split::Model(_) => rollup
            .split_model(split)
            .map(|m| m.short.as_str())
            .into_iter()
            .collect(),
        Split::Agent(_) => rollup.split_agent(split).into_iter().collect(),
    }
}

/// The names `ids` stand for in `table`, each once.
fn names<'a, T>(ids: &IdSet, table: &'a [T], name: impl Fn(&'a T) -> &'a str) -> Vec<&'a str> {
    let mut out: Vec<&str> = Vec::new();
    for name in ids.iter().filter_map(|id| table.get(id)).map(name) {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

fn fill_cells(cells: &mut [String; 6], u: &Usage) {
    cells.iter_mut().for_each(String::clear);
    let [input, output, cache_write, cache_read, total, cost] = cells;
    write_number(input, u.tokens.input);
    write_number(output, u.tokens.output);
    write_number(cache_write, u.tokens.cache_write);
    write_number(cache_read, u.tokens.cache_read);
    write_number(total, u.tokens.total());
    write_cost(cost, u.cost.total());
}

/// The dollars behind each token column, which show what drives spend.
///
/// Their total adds up the cells as printed, rounded to cents: summing
/// the exact values could show four `<$0.01` cells next to a `$0.02`. It
/// can differ from the "Total" row's cost by a cent.
fn fill_prices(cells: &mut [String; 6], c: Cost) {
    cells.iter_mut().for_each(String::clear);
    let [input, output, cache_write, cache_read, total, _] = cells;
    write_cost(input, c.input);
    write_cost(output, c.output);
    write_cost(cache_write, c.cache_write);
    write_cost(cache_read, c.cache_read);
    let cents: f64 = [c.input, c.output, c.cache_write, c.cache_read]
        .map(|d| (d * 100.0).round())
        .iter()
        .sum();
    write_cost(total, cents / 100.0);
}

/// Plain, machine-readable rendering for `--plain`: one tab-separated
/// record per row, raw integers (no thousands separators), raw cost
/// (no `$`), no box-drawing, no color — so `grep`/`awk`/`cut` work
/// without fighting the pretty table. A single leading `#` header line
/// names the columns; everything after is data. This is clig.dev's
/// "provide a --plain for scripts" guideline.
pub fn print_plain(report: &Report, opts: &Options) -> std::io::Result<()> {
    use std::fmt::Write as _;
    let first_col = match report.bucket {
        Bucket::Day => "date",
        Bucket::Week => "week",
        Bucket::Month => "month",
        Bucket::Session => "session",
        Bucket::Block => "block_start",
    };
    let second_col = if opts.instances { "projects" } else { "models" };
    // Under --no-cost the field goes, header included, so an awk field
    // index stays meaningful either way.
    let cost_hdr = if opts.no_cost { "" } else { "\tcost_usd" };

    let mut buf = String::with_capacity(8_192);
    let _ = writeln!(
        buf,
        "#{first_col}\t{second_col}\tinput\toutput\tcache_create\tcache_read\ttotal{cost_hdr}"
    );
    for (key, row) in report.rows() {
        let label = report.label(key, opts);
        let names = second_column(&report.rollup, key.split, row, opts).join(",");
        let t = row.usage.tokens;
        let _ = write!(
            buf,
            "{label}\t{names}\t{}\t{}\t{}\t{}\t{}",
            t.input,
            t.output,
            t.cache_write,
            t.cache_read,
            t.total()
        );
        if !opts.no_cost {
            let _ = write!(buf, "\t{:.4}", row.usage.cost.total());
        }
        buf.push('\n');
    }
    std::io::stdout().lock().write_all(buf.as_bytes())
}

fn last_activity(ts: i64, opts: &Options) -> String {
    super::fmt::format_date(crate::source::day_to_date(opts.zone.day_of(ts)), opts)
}

// ── Row primitives ──

const fn num_widths(w: &Widths) -> [usize; 6] {
    [
        w.input,
        w.output,
        w.cache_create,
        w.cache_read,
        w.total,
        w.cost,
    ]
}

/// Pair each numeric cell with its column width, dropping the columns
/// set to zero.
///
/// A zero width means "omit this column", not "render an empty cell" —
/// the same convention `last_activity` and `limit` already use. That is
/// how `--no-cost` removes the cost column without every row builder
/// needing to know the array got shorter.
fn num_cells<'a>(w: &Widths, nums: &'a [&'a str; 6]) -> impl Iterator<Item = (&'a str, usize)> {
    nums.iter()
        .copied()
        .zip(num_widths(w))
        .filter(|&(_, cw)| cw > 0)
}

// Build a horizontal separator line once. Used by `print` to precompute
// the top/middle/bottom borders, then pushed into the output buffer
// each time we need one — instead of re-allocating the eight `seg`
// strings every render.
fn build_hline(w: &Widths, left: char, mid: char, right: char) -> String {
    let cap = (w.label
        + w.models
        + w.input
        + w.output
        + w.cache_create
        + w.cache_read
        + w.total
        + w.cost
        + w.last_activity
        + w.limit
        + 20)
        * 3
        + 32;
    let mut s = String::with_capacity(cap);
    s.push(left);
    push_seg(&mut s, w.label);
    s.push(mid);
    push_seg(&mut s, w.models);
    for c in num_widths(w).into_iter().filter(|&c| c > 0) {
        s.push(mid);
        push_seg(&mut s, c);
    }
    if w.last_activity > 0 {
        s.push(mid);
        push_seg(&mut s, w.last_activity);
    }
    if w.limit > 0 {
        s.push(mid);
        push_seg(&mut s, w.limit);
    }
    s.push(right);
    s.push('\n');
    s
}

fn push_seg(s: &mut String, n: usize) {
    // Append `n + 2` copies of "─" (3 bytes each) directly into the
    // pre-sized buffer. Avoids the intermediate `String` that
    // `"─".repeat` would allocate.
    for _ in 0..(n + 2) {
        s.push('─');
    }
}

#[derive(Default)]
struct Row<'a> {
    label: &'a str,
    extra: &'a str,
    nums: [&'a str; 6],
    tail: &'a str,
    limit: &'a str,
    highlight: bool,
    /// Per-row color override for the limit cell (green/yellow/red).
    /// `None` means fall back to the row's highlight color.
    limit_color: Option<&'static str>,
}

// Truncate a variable-width cell (label / model / date) to `w` display
// columns with a trailing ellipsis, so an over-long session name or
// localized date can't overrun the column and break box alignment.
// Measures DISPLAY columns, not chars — CJK/emoji are 2 cells wide, so
// char-count math under-measures them and blows the box borders out of
// alignment. Returns `Borrowed` (no allocation) for the in-width case.
fn fit_cell(s: &str, w: usize) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    // ASCII fast path: bytes == display columns.
    let width = if s.is_ascii() {
        s.len()
    } else {
        UnicodeWidthStr::width(s)
    };
    if w == 0 || width <= w {
        return Cow::Borrowed(s);
    }
    let budget = w.saturating_sub(1); // reserve one column for '…'
    let mut out = String::with_capacity(s.len().min(4 * w));
    let mut used = 0;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > budget {
            break;
        }
        used += cw;
        out.push(ch);
    }
    out.push('…');
    Cow::Owned(out)
}

// Display width of a cell for manual padding. `{s:<w$}` pads by char
// count, which under-pads wide glyphs — every left-aligned variable
// cell pads via this instead.
fn cell_width(s: &str) -> usize {
    use unicode_width::UnicodeWidthStr;
    if s.is_ascii() {
        s.len()
    } else {
        UnicodeWidthStr::width(s)
    }
}

fn write_row(buf: &mut String, w: &Widths, r: &Row<'_>) {
    use std::fmt::Write as _;
    let reset = super::fmt::reset();
    let (pre, post) = if r.highlight {
        (super::fmt::yellow(), reset)
    } else {
        ("", "")
    };
    let label = fit_cell(r.label, w.label);
    let extra = fit_cell(r.extra, w.models);
    let _ = write!(
        buf,
        "│ {pre}{label}{lpad:<lw$}{post} │ {pre}{extra}{epad:<ew$}{post}",
        lpad = "",
        lw = w.label.saturating_sub(cell_width(&label)),
        epad = "",
        ew = w.models.saturating_sub(cell_width(&extra)),
    );
    for (v, cw) in num_cells(w, &r.nums) {
        let _ = write!(buf, " │ {pre}{v:>cw$}{post}");
    }
    if w.last_activity > 0 {
        let tail = fit_cell(r.tail, w.last_activity);
        let _ = write!(
            buf,
            " │ {pre}{tail}{tpad:<tw$}{post}",
            tpad = "",
            tw = w.last_activity.saturating_sub(cell_width(&tail)),
        );
    }
    if w.limit > 0 {
        let (lpre, lpost) = match r.limit_color {
            Some(c) => (c, reset),
            None => (pre, post),
        };
        let _ = write!(
            buf,
            " │ {lpre}{limit:<w$}{lpost}",
            limit = r.limit,
            w = w.limit
        );
    }
    buf.push_str(" │\n");
}

/// A summary row: `label` and `nums` in `color`, the other cells blank.
fn write_summary(buf: &mut String, w: &Widths, color: &str, label: &str, nums: [&str; 6]) {
    use std::fmt::Write as _;
    let reset = super::fmt::reset();
    let blank = "";
    let _ = write!(
        buf,
        "│ {color}{label:<lw$}{reset} │ {blank:<ew$}",
        lw = w.label,
        ew = w.models,
    );
    for (v, cw) in num_cells(w, &nums) {
        let _ = write!(buf, " │ {color}{v:>cw$}{reset}");
    }
    for cw in [w.last_activity, w.limit].into_iter().filter(|&c| c > 0) {
        let _ = write!(buf, " │ {blank:<cw$}");
    }
    buf.push_str(" │\n");
}

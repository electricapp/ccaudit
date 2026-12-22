// Shared renderer helpers: column widths, ANSI, number/cost formatting,
// bucket labels, key sorting, title box.

use crate::cache::Bucket;
use crate::cli::{Cmd, Options};
use crate::source::day_to_date;
use crate::tz::Zone;

// ── Column widths ──

#[derive(Clone, Copy)]
pub struct Widths {
    pub label: usize,
    pub models: usize,
    pub input: usize,
    pub output: usize,
    pub cache_create: usize,
    pub cache_read: usize,
    pub total: usize,
    pub cost: usize,
    /// Width of the optional trailing "Last Activity" column. `0` means
    /// the column is omitted (most reports). Session reports set it to
    /// 12 to fit `YYYY-MM-DD`.
    pub last_activity: usize,
    /// Width of the optional trailing "Limit" column. `0` means the
    /// column is omitted. `blocks` with `--cost-limit` sets it to fit
    /// "XXX.X% ████████" (~15 visible chars).
    pub limit: usize,
}

pub const NORMAL: Widths = Widths {
    label: 12,
    models: 43,
    input: 9,
    output: 11,
    cache_create: 13,
    cache_read: 15,
    total: 15,
    cost: 11,
    last_activity: 0,
    limit: 0,
};

// Compact widths fit every header string (what ccusage does). Dropping
// columns would be an additional lever but makes row semantics
// confusing — keep shape, shrink cells.
pub const COMPACT: Widths = Widths {
    label: 10,
    models: 20,
    input: 7,
    output: 9,
    cache_create: 12,
    cache_read: 11,
    total: 13,
    cost: 10,
    last_activity: 0,
    limit: 0,
};

// ── ANSI ──
//
// Color is a runtime decision (TTY + NO_COLOR + --no-color), computed
// once in `main` and stored here. Each accessor returns the escape
// sequence when color is on and `""` when off, so call sites bind a
// local (e.g. `let YELLOW = yellow();`) and their format strings stay
// byte-identical whether or not color is enabled. Defaults to OFF so a
// caller that forgets to initialize never leaks escapes into a pipe.

use std::sync::atomic::{AtomicBool, Ordering};

static COLOR: AtomicBool = AtomicBool::new(false);

/// Set once at startup from `main`'s TTY/env/flag decision.
pub fn set_color(on: bool) {
    COLOR.store(on, Ordering::Relaxed);
}

/// Whether ANSI color is currently enabled.
pub fn color_enabled() -> bool {
    COLOR.load(Ordering::Relaxed)
}

pub fn yellow() -> &'static str {
    if color_enabled() { "\x1b[33m" } else { "" }
}
pub fn green() -> &'static str {
    if color_enabled() { "\x1b[32m" } else { "" }
}
pub fn red() -> &'static str {
    if color_enabled() { "\x1b[31m" } else { "" }
}
pub fn dim() -> &'static str {
    if color_enabled() { "\x1b[2m" } else { "" }
}
pub fn reset() -> &'static str {
    if color_enabled() { "\x1b[0m" } else { "" }
}

// ── Cost-limit progress bar ──

// Visible width of the "Limit" cell: "100.0% ████████" = 6 + 1 + 8 = 15.
// Kept stable regardless of percent so the column aligns.
pub const LIMIT_BAR_WIDTH: usize = 8;
pub const LIMIT_CELL_WIDTH: usize = 15;

/// Color for the limit bar: green <60%, yellow 60–80%, red ≥80%.
/// Thresholds mirror ccmonitor (Safe / Caution / Danger). Returns `""`
/// when color is disabled (see the `ANSI` accessors above).
pub fn limit_color(pct: f64) -> &'static str {
    if pct >= 80.0 {
        red()
    } else if pct >= 60.0 {
        yellow()
    } else {
        green()
    }
}

/// Render a progress bar `"XXX.X% ████░░░░"` of `LIMIT_CELL_WIDTH`
/// visible columns. Percent is clamped at 999.9% so a runaway block
/// doesn't blow out the column.
pub fn format_limit_cell(pct: f64) -> String {
    let clamped = pct.clamp(0.0, 999.9);
    let filled = ((clamped / 100.0).min(1.0) * LIMIT_BAR_WIDTH as f64).round() as usize;
    let mut s = String::with_capacity(LIMIT_CELL_WIDTH * 3);
    use std::fmt::Write as _;
    let _ = write!(s, "{clamped:>5.1}% ");
    for i in 0..LIMIT_BAR_WIDTH {
        s.push(if i < filled { '█' } else { '░' });
    }
    s
}

// ── Number / cost formatting ──
//
// Underscore separator chosen because it reads cleanly in the dense
// fixed-width table cells AND matches what the TUI/web surfaces have
// always used. One canonical impl here, called by table/json/statusline
// (Rust) and mirrored by web.rs's JS regex (`replace(.../g,'_')`).

pub const THOUSANDS_SEP: char = '_';

/// Append a formatted number with thousands separators to `out`.
///
/// Reuses the buffer — call sites that render a stream of cells can
/// keep a single `String` scratch alive across rows instead of
/// allocating per cell.
pub fn write_number(out: &mut String, n: u64) {
    // itoa is a few ns per conversion vs. ~50ns for the default Display
    // (uses format_args! machinery). Then we splice thousands separators.
    let mut itoa_buf = itoa::Buffer::new();
    let s = itoa_buf.format(n);
    let b = s.as_bytes();
    out.reserve(b.len() + b.len() / 3);
    for (i, &c) in b.iter().enumerate() {
        if i > 0 && (b.len() - i).is_multiple_of(3) {
            out.push(THOUSANDS_SEP);
        }
        out.push(c as char);
    }
}

pub fn format_number(n: u64) -> String {
    let mut out = String::new();
    write_number(&mut out, n);
    out
}

/// Append a cost string (`$X_YYY.ZZ`) to `out`. See `write_number` for
/// the rationale on the `_into`-style API.
pub fn write_cost(out: &mut String, c: f64) {
    // Fixed 2-decimal currency with thousands separators on the dollar
    // portion ($5706.77 → $5_706.77). Convert to cents to dodge fp
    // formatting drift. Negative-defensive though we don't expect them.
    // The "<$0.01" branch matches the JS `fc()` helper exactly so a row
    // priced at half a cent doesn't show as `$0.00` in the CLI but
    // `<$0.01` on the web — the two views must agree visibly.
    if c > 0.0 && c < 0.01 {
        out.push_str("<$0.01");
        return;
    }
    let cents = (c * 100.0).round() as i64;
    let sign = if cents < 0 { "-$" } else { "$" };
    let abs = cents.unsigned_abs();
    let dollars = abs / 100;
    let frac = abs % 100;
    out.push_str(sign);
    write_number(out, dollars);
    out.push('.');
    out.push((b'0' + (frac as u8 / 10)) as char);
    out.push((b'0' + (frac as u8 % 10)) as char);
}

pub fn format_cost(c: f64) -> String {
    let mut out = String::new();
    write_cost(&mut out, c);
    out
}

// ── Dates ──

pub const DATE_FMT: &str = "%Y-%m-%d";
pub const DATETIME_FMT: &str = "%Y-%m-%d %H:%M";
pub const DATETIME_SHORT_FMT: &str = "%m/%d %H:%M";

pub fn format_date(d: chrono::NaiveDate, opts: &Options) -> String {
    #[cfg(feature = "locale")]
    {
        if opts.locale.is_some() {
            return d.format_localized("%x", chrono_locale(opts)).to_string();
        }
    }
    let _ = opts;
    d.format(DATE_FMT).to_string()
}

/// `dt` on `zone`'s clock.
pub fn format_datetime(dt: chrono::DateTime<chrono::Utc>, zone: &Zone) -> String {
    on_clock(dt, zone).format(DATETIME_FMT).to_string()
}

pub fn format_datetime_short(dt: chrono::DateTime<chrono::Utc>, zone: &Zone) -> String {
    on_clock(dt, zone).format(DATETIME_SHORT_FMT).to_string()
}

fn on_clock(dt: chrono::DateTime<chrono::Utc>, zone: &Zone) -> chrono::DateTime<chrono::Utc> {
    dt + chrono::Duration::seconds(i64::from(zone.offset_at(dt.timestamp())))
}

// ── Labels ──

pub fn title_for(opts: &Options, provider: &str) -> String {
    let scope = match opts.cmd {
        Cmd::Weekly => "Weekly",
        Cmd::Monthly => "Monthly",
        Cmd::Session => "Session",
        Cmd::Blocks => "5-Hour Blocks",
        _ => "Daily",
    };
    let base = format!("{provider} Token Usage Report - {scope}");
    if opts.tz_label != "UTC" {
        format!("{base} ({})", opts.tz_label)
    } else {
        base
    }
}

/// The label of bucket `key`; `projects` holds [`project_labels`].
pub fn label_for(bucket: Bucket, key: i64, projects: &[String], opts: &Options) -> String {
    match bucket {
        Bucket::Day => format_date(day_to_date(key as i32), opts),
        // A week goes by its Monday.
        Bucket::Week => format_date(day_to_date(crate::cache::week_start_day(key)), opts),
        Bucket::Month => format!("{:04}-{:02}", key.div_euclid(12), key.rem_euclid(12) + 1),
        Bucket::Session => projects.get(key as usize).cloned().unwrap_or_default(),
        Bucket::Block => chrono::DateTime::from_timestamp(key, 0)
            .map(|dt| format_datetime(dt, &opts.zone))
            .unwrap_or_default(),
    }
}

/// How each project is shown: its [`ccusage_stem`], or its full name when
/// another project has the same stem.
pub fn project_labels(names: &[String]) -> Vec<String> {
    let stems: Vec<String> = names.iter().map(|n| ccusage_stem(n)).collect();
    names
        .iter()
        .zip(&stems)
        .map(|(name, stem)| {
            let shared = stems.iter().filter(|s| *s == stem).count() > 1;
            if shared { name } else { stem }.clone()
        })
        .collect()
}

/// ccusage-style session label: last two `/`-separated components of
/// the prettified project name, joined with `-`. e.g.
/// `phonon/crates/power/monitor` → `power-monitor`,
/// `code/ccaudit` → `code-ccaudit`.
pub fn ccusage_stem(project: &str) -> String {
    let mut rev = project.rsplit('/').filter(|s| !s.is_empty());
    let last = rev.next().unwrap_or("");
    match rev.next() {
        Some(prev) => format!("{prev}-{last}"),
        None => last.to_string(),
    }
}

#[cfg(feature = "locale")]
pub fn chrono_locale(opts: &Options) -> chrono::Locale {
    opts.locale
        .as_deref()
        .and_then(|l| {
            let norm = l.replace('-', "_");
            norm.as_str().try_into().ok()
        })
        .unwrap_or(chrono::Locale::POSIX)
}

// ── Title box ──

pub fn write_title(buf: &mut String, title: &str) {
    use std::fmt::Write as _;
    let inner = title.chars().count() + 4;
    let top: String = "─".repeat(inner);
    let spaces = " ".repeat(inner);
    let _ = writeln!(buf);
    let _ = writeln!(buf, " ╭{top}╮");
    let _ = writeln!(buf, " │{spaces}│");
    let _ = writeln!(buf, " │  {title}  │");
    let _ = writeln!(buf, " │{spaces}│");
    let _ = writeln!(buf, " ╰{top}╯");
    let _ = writeln!(buf);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::format_cost;

    #[test]
    fn cents_below_ten_are_two_digits() {
        // Regression: the cents field must always render exactly two
        // digits. A zero-pad branch that fired *in addition* to a
        // two-digit writer once produced "$10.000" / "$5.005".
        assert_eq!(format_cost(10.00), "$10.00");
        assert_eq!(format_cost(5.05), "$5.05");
        assert_eq!(format_cost(1.09), "$1.09");
        assert_eq!(format_cost(0.07), "$0.07");
        assert_eq!(format_cost(0.00), "$0.00");
    }

    #[test]
    fn cents_ten_and_above_are_two_digits() {
        assert_eq!(format_cost(12.50), "$12.50");
        assert_eq!(format_cost(3.99), "$3.99");
        assert_eq!(format_cost(0.99), "$0.99");
    }

    #[test]
    fn thousands_separator_on_dollars_only() {
        assert_eq!(format_cost(5706.77), "$5_706.77");
        assert_eq!(format_cost(1_234_567.89), "$1_234_567.89");
    }

    #[test]
    fn sub_cent_matches_web_fc_helper() {
        // Half a cent shows "<$0.01" (not "$0.00") to agree with the web.
        assert_eq!(format_cost(0.005), "<$0.01");
        assert_eq!(format_cost(0.001), "<$0.01");
    }

    #[test]
    fn negative_costs_are_defensive() {
        assert_eq!(format_cost(-5.05), "-$5.05");
        assert_eq!(format_cost(-12.50), "-$12.50");
    }
}

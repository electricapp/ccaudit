// JSON output mirroring what ccusage emits with --json.

use super::Report;
use crate::cli::Options;
use crate::usage::Usage;
use serde::Serialize;

#[derive(Serialize)]
struct JsonReport<'a> {
    command: &'a str,
    timezone: &'a str,
    totals: JsonUsage,
    rows: Vec<JsonRow<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    carbon: Option<JsonCarbon>,
    /// Models in the report that no table prices, so a consumer can tell
    /// "cost is $0" from "cost is unknown". Left out when there are none:
    /// its presence is the signal.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unpriced_models: Vec<JsonUnpriced<'a>>,
}

#[derive(Serialize)]
struct JsonUnpriced<'a> {
    model: &'a str,
    resolution: &'static str,
}

#[derive(Serialize)]
struct JsonCarbon {
    energy_kwh: f64,
    co2_kg: f64,
    tree_years: f64,
    tree_days: f64,
    methodology: &'static str,
}

#[derive(Serialize)]
struct JsonUsage {
    input: u64,
    output: u64,
    cache_create: u64,
    cache_read: u64,
    total_tokens: u64,
    /// Left out under `--no-cost` rather than zeroed: a consumer reading
    /// `.cost_usd` should fail loudly, not believe the run was free.
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
}

impl JsonUsage {
    fn new(u: &Usage, opts: &Options) -> Self {
        Self {
            input: u.tokens.input,
            output: u.tokens.output,
            cache_create: u.tokens.cache_write,
            cache_read: u.tokens.cache_read,
            total_tokens: u.tokens.total(),
            cost_usd: (!opts.no_cost).then(|| u.cost.total()),
        }
    }
}

#[derive(Serialize)]
struct JsonRow<'a> {
    key: String,
    /// The model this row is for, under `--breakdown`.
    model: Option<&'a str>,
    /// The provider this row is for, under `--by-agent`.
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<&'a str>,
    models: Vec<&'a str>,
    projects: Vec<&'a str>,
    #[serde(flatten)]
    usage: JsonUsage,
    api_calls: u64,
    active: bool,
    /// `blocks` with `--cost-limit` only; the whole block's, so the rows
    /// of a `--breakdown` share it.
    #[serde(skip_serializing_if = "Option::is_none")]
    limit_pct: Option<f64>,
}

pub fn print(report: &Report, opts: &Options) -> std::io::Result<()> {
    let rollup = &report.rollup;
    let limit_pct = report.limit_pct(opts);
    let now = chrono::Utc::now().timestamp();
    let rows = report
        .rows()
        .map(|(key, row)| JsonRow {
            key: report.label(key, opts),
            model: rollup.split_model(key.split).map(|m| m.raw.as_str()),
            agent: rollup.split_agent(key.split),
            models: row
                .models
                .iter()
                .filter_map(|id| Some(rollup.models.get(id)?.raw.as_str()))
                .collect(),
            projects: row
                .projects
                .iter()
                .filter_map(|id| Some(rollup.projects.get(id)?.as_str()))
                .collect(),
            usage: JsonUsage::new(&row.usage, opts),
            api_calls: row.usage.calls,
            active: report.is_active(key, now),
            limit_pct: limit_pct.get(&key.bucket).copied(),
        })
        .collect();
    let total = report.total();
    let carbon = opts.carbon.then(|| {
        let c = super::carbon::compute(total.tokens);
        JsonCarbon {
            energy_kwh: c.energy_kwh,
            co2_kg: c.co2_kg,
            tree_years: c.tree_years,
            tree_days: c.tree_days,
            methodology: "arXiv:2505.09598 / IEA 2024 grid avg 0.390 kg/kWh / EEA tree 14 kg/yr",
        }
    });
    let doc = JsonReport {
        command: opts.cmd.as_str(),
        timezone: &opts.tz_label,
        totals: JsonUsage::new(&total, opts),
        rows,
        carbon,
        unpriced_models: rollup
            .unpriced
            .iter()
            .map(|model| JsonUnpriced {
                model,
                resolution: "unknown",
            })
            .collect(),
    };
    // Streamed: --breakdown over a year of logs makes megabytes.
    use std::io::Write as _;
    let mut w = std::io::BufWriter::new(std::io::stdout().lock());
    serde_json::to_writer_pretty(&mut w, &doc).map_err(std::io::Error::other)?;
    w.write_all(b"\n")?;
    w.flush()
}

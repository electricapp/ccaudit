// What must hold for any set of logs.
//
// One corpus has everything that has made reports disagree: two
// providers, subagents in worktrees, sessions that start in the same
// second and share messages, several models, and usage around midnight.
// Every view is held to the same totals over it.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod common;

use common::{
    AssistantLine, Harness, assistant_line, codex_session, read_stderr, read_stdout, user_line,
};
use serde_json::Value;
use std::io::Write as _;
use std::path::{Path, PathBuf};

const START: &str = "2026-04-01T23:50:00.000Z";
const LATER: &str = "2026-04-02T00:20:00.000Z";

fn reply(id: &str, model: &str, ts: &str, output: u64) -> String {
    assistant_line(&AssistantLine {
        msg_id: id,
        model,
        iso_ts: ts,
        input: 10,
        output,
        cache_read: 1_000,
        cache_create: 100,
        text: "ok",
    })
}

/// `line` with the working directory Claude Code records.
fn run_in(cwd: &str, line: &str) -> String {
    let mut v: Value = serde_json::from_str(line).unwrap();
    v["cwd"] = cwd.into();
    v.to_string()
}

fn write(h: &Harness, slug: &str, rel: &str, lines: &[String]) -> PathBuf {
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    h.write_jsonl_nested(slug, rel, &lines)
}

const APP: &str = "-Users-me-code-my-app";

fn corpus() -> Harness {
    let h = Harness::new();
    let shared = reply("shared", "claude-opus-4-8", START, 50_000);
    let _ = write(
        &h,
        APP,
        "s1.jsonl",
        &[
            run_in("/Users/me/code/my-app", &user_line("hi", START)),
            shared.clone(),
            reply("a1", "claude-haiku-4-5", LATER, 700),
        ],
    );
    let _ = write(
        &h,
        APP,
        "s1/subagents/agent-1.jsonl",
        &[run_in(
            "/Users/me/code/my-app/.claude/worktrees/agent-1",
            &reply("sub1", "claude-opus-4-8", LATER, 9_000),
        )],
    );
    let _ = write(
        &h,
        "-Users-me-code-other",
        "fork.jsonl",
        &[
            run_in("/Users/me/code/other", &user_line("hi", START)),
            shared,
            reply("b1", "claude-opus-4-8", LATER, 300),
        ],
    );
    let codex = codex_session("cdx", "gpt-5", 1_000, 200, 400);
    let codex: Vec<&str> = codex.iter().map(String::as_str).collect();
    let _ = h.write_codex_rollout(("2026", "04", "01"), "cdx", &codex);
    h
}

fn json(h: &Harness, args: &[&str]) -> Value {
    let out = h.run(&[args, &["--json", "--offline"]].concat());
    assert!(
        out.status.success(),
        "{args:?} failed:\n{}",
        read_stderr(&out)
    );
    serde_json::from_str(&read_stdout(&out)).unwrap()
}

fn cost(v: &Value) -> f64 {
    v["totals"]["cost_usd"].as_f64().unwrap()
}

#[track_caller]
fn assert_close(got: f64, want: f64, what: &str) {
    assert!((got - want).abs() < 1e-9, "{what}: {got} != {want}");
}

/// The web index of one provider.
fn web_index(h: &Harness, source: &str) -> Value {
    let dir = h.home.path().join("site");
    let out = h.run(&[
        "web",
        "--no-serve",
        "--offline",
        "--out",
        dir.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", read_stderr(&out));
    serde_json::from_slice(&std::fs::read(dir.join(source).join("index.json")).unwrap()).unwrap()
}

fn sum_columns(usage: &Value, columns: std::ops::Range<usize>) -> f64 {
    usage
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| columns.clone().map(move |c| row[c].as_f64().unwrap()))
        .sum()
}

#[test]
fn every_view_adds_up_to_the_same_total() {
    let h = corpus();
    let want = cost(&json(&h, &["daily"]));
    assert!(want > 0.0);
    for cmd in ["daily", "weekly", "monthly", "session", "blocks"] {
        for tz in ["UTC", "Local", "-05:00", "+05:45"] {
            for split in [&[][..], &["--breakdown"]] {
                let args = [&[cmd, "--timezone", tz], split].concat();
                assert_close(cost(&json(&h, &args)), want, &args.join(" "));
            }
        }
    }
    let index = web_index(&h, "claude-code");
    let web: f64 = index["projects"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|p| p["sessions"].as_array().unwrap())
        .map(|s| sum_columns(&s["usage"], 6..10))
        .sum();
    assert_close(web, want, "web");
}

#[test]
fn all_providers_keep_their_own_models() {
    let h = corpus();
    let by_model = |args: &[&str]| -> Vec<(String, f64)> {
        let mut rows: Vec<(String, f64)> = json(&h, args)["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["model"].as_str().unwrap().to_owned(),
                    r["cost_usd"].as_f64().unwrap(),
                )
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    };
    let mut want = by_model(&["monthly", "--breakdown"]);
    want.extend(by_model(&["monthly", "--breakdown", "--source", "codex"]));
    want.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(by_model(&["monthly", "--breakdown", "--all"]), want);
}

#[test]
fn a_project_is_one_thing_in_every_view() {
    let h = corpus();
    let rows = json(&h, &["session"]);
    let mut names: Vec<&str> = rows["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["projects"][0].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["code/my-app", "code/other"],
        "no worktree of its own"
    );

    let index = web_index(&h, "claude-code");
    for p in index["projects"].as_array().unwrap() {
        let name = p["name"].as_str().unwrap();
        let web: f64 = p["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| sum_columns(&s["usage"], 6..10))
            .sum();
        assert_close(web, cost(&json(&h, &["daily", "--project", name])), name);
    }
}

/// Appending to either of two sessions that started together leaves the
/// messages they share where a cold build puts them.
#[test]
fn an_append_doesnt_move_other_sessions_usage() {
    let h = corpus();
    let _ = json(&h, &["session"]);
    let logs = h.home.path().join(".claude/projects");
    for (i, rel) in [
        "-Users-me-code-my-app/s1.jsonl",
        "-Users-me-code-other/fork.jsonl",
    ]
    .iter()
    .enumerate()
    {
        append(
            &logs.join(rel),
            &reply(&format!("n{i}"), "claude-opus-4-8", LATER, 1),
        );
        let warm = json(&h, &["session", "--breakdown"]);
        std::fs::remove_file(db(&h)).unwrap();
        assert_eq!(warm, json(&h, &["session", "--breakdown"]), "after {rel}");
    }
}

fn append(path: &Path, line: &str) {
    let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(f, "{line}").unwrap();
}

fn db(h: &Harness) -> PathBuf {
    h.home.path().join(".claude/ccaudit-cache/claude-code.db")
}

/// A status bar polls a live session every few hundred milliseconds; a
/// few new lines are counted without rewriting the whole history for them.
#[test]
fn a_small_live_append_is_counted_but_not_written_out() {
    let h = corpus();
    let before = cost(&json(&h, &["daily"]));
    let saved = std::fs::read(db(&h)).unwrap();
    let log = h
        .home
        .path()
        .join(".claude/projects")
        .join(APP)
        .join("s1.jsonl");
    append(&log, &reply("live", "claude-opus-4-8", LATER, 1_000));

    let live = cost(&json(&h, &["daily"]));
    assert!(live > before);
    assert_eq!(
        std::fs::read(db(&h)).unwrap(),
        saved,
        "not while it is live"
    );

    let quiet = std::time::SystemTime::now() - std::time::Duration::from_mins(5);
    std::fs::File::options()
        .append(true)
        .open(&log)
        .and_then(|f| f.set_modified(quiet))
        .unwrap();
    assert_close(cost(&json(&h, &["daily"])), live, "once it is quiet");
    assert_ne!(std::fs::read(db(&h)).unwrap(), saved, "written out then");
}

/// 5 billion tokens of one kind on one day: more than 32 bits hold.
#[test]
fn a_days_tokens_dont_saturate() {
    let h = Harness::new();
    let lines: Vec<String> = (0..5)
        .map(|i| {
            assistant_line(&AssistantLine {
                msg_id: &format!("m{i}"),
                model: "claude-opus-4-8",
                iso_ts: START,
                input: 0,
                output: 0,
                cache_read: 1_000_000_000,
                cache_create: 0,
                text: "x",
            })
        })
        .collect();
    let _ = write(&h, APP, "big.jsonl", &lines);
    let v = json(&h, &["daily", "--timezone", "UTC"]);
    assert_eq!(v["totals"]["cache_read"].as_u64(), Some(5_000_000_000));
}

/// A model no table prices is named on every run, however it was cached
/// and whichever way the report adds it up.
#[test]
fn an_unpriced_model_is_always_named() {
    let h = Harness::new();
    let line = reply("m", "claude-unheard-of-9", START, 1_000);
    let _ = write(&h, APP, "s.jsonl", &[line]);
    for _cold_then_warm in 0..2 {
        for tz in ["UTC", "+01:00"] {
            let v = json(&h, &["daily", "--timezone", tz]);
            assert_eq!(v["unpriced_models"][0]["model"], "claude-unheard-of-9");
            let out = h.run(&["daily", "--offline", "--timezone", tz]);
            assert!(read_stderr(&out).contains("claude-unheard-of-9"), "{tz}");
        }
    }
}

#[test]
fn the_status_line_marks_a_cost_it_cannot_know() {
    let h = Harness::new();
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let log = write(
        &h,
        APP,
        "s.jsonl",
        &[reply("a", "claude-opus-4-8", &now, 10)],
    );
    let line = || read_stdout(&h.run(&["statusline"]));
    assert!(!line().contains('+'), "{}", line());
    append(&log, &reply("b", "claude-unheard-of-9", &now, 10));
    assert_eq!(line().matches('+').count(), 2, "{}", line());
}

/// A `curl` that serves `prices` and counts how often it is asked.
#[cfg(unix)]
fn with_curl(h: &Harness, prices: &str) -> (String, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = h.home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("prices"), prices).unwrap();
    let calls = bin.join("calls");
    let script = format!(
        "#!/bin/sh\necho call >> '{}'\ncat '{}'\n",
        calls.display(),
        bin.join("prices").display()
    );
    std::fs::write(bin.join("curl"), script).unwrap();
    std::fs::set_permissions(bin.join("curl"), std::fs::Permissions::from_mode(0o755)).unwrap();
    (format!("{}:/usr/bin:/bin", bin.display()), calls)
}

#[cfg(unix)]
fn run_online(h: &Harness, path: &str, args: &[&str]) -> (Value, String) {
    let args = [args, &["--json"]].concat();
    let out = h.run_with_env(&args, &[("PATH", path), ("CCAUDIT_PROF", "1")]);
    assert!(out.status.success(), "{}", read_stderr(&out));
    (
        serde_json::from_str(&read_stdout(&out)).unwrap(),
        read_stderr(&out),
    )
}

#[cfg(unix)]
#[test]
fn a_model_litellm_lacks_is_asked_about_once() {
    let h = Harness::new();
    let log = write(
        &h,
        APP,
        "s.jsonl",
        &[reply("m0", "claude-unheard-of-9", START, 1_000)],
    );
    let known =
        r#"{"claude-opus-4-8":{"input_cost_per_token":5e-06,"output_cost_per_token":2.5e-05}}"#;
    let (path, calls) = with_curl(&h, known);
    for i in 1..4 {
        let _ = run_online(&h, &path, &["daily"]);
        append(
            &log,
            &reply(&format!("m{i}"), "claude-unheard-of-9", LATER, 1),
        );
    }
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);

    // Another new model is a new question.
    append(&log, &reply("x", "claude-newer-10", LATER, 1));
    let _ = run_online(&h, &path, &["daily"]);
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 2);
}

/// New prices re-price what is cached, for every provider in the report,
/// without parsing a log again.
#[cfg(unix)]
#[test]
fn fetched_prices_apply_to_every_provider_at_once() {
    let h = corpus();
    let _ = write(
        &h,
        APP,
        "new.jsonl",
        &[reply("n", "claude-unheard-of-9", START, 1_000_000)],
    );
    let prices = r#"{
        "claude-unheard-of-9":{"input_cost_per_token":0,"output_cost_per_token":2.5e-05},
        "gpt-5":{"input_cost_per_token":0,"output_cost_per_token":1}}"#;
    let (path, _) = with_curl(&h, prices);
    let _ = json(&h, &["daily", "--all"]);
    let (v, log) = run_online(&h, &path, &["monthly", "--all", "--breakdown"]);
    let cost_of = |model: &str| {
        v["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["model"] == model)
            .and_then(|r| r["cost_usd"].as_f64())
    };
    assert_close(cost_of("claude-unheard-of-9").unwrap(), 25.0, "claude");
    assert_close(cost_of("gpt-5").unwrap(), 400.0, "codex");
    assert!(v["unpriced_models"].is_null());
    assert!(log.contains("prices changed"), "{log}");
    assert!(!log.contains("no cache file"), "logs were kept:\n{log}");
}

/// `prices.json` put in place by hand counts, whatever its mtime says.
#[test]
fn replaced_prices_apply_even_when_older() {
    let h = Harness::new();
    let _ = write(
        &h,
        APP,
        "s.jsonl",
        &[reply("m", "claude-opus-4-8", START, 1_000_000)],
    );
    let path = h.home.path().join(".claude/ccaudit-cache/prices.json");
    let mut hours_ago = 1;
    let mut cost_at = |rate: &str| {
        let body = format!(
            r#"{{"claude-opus-4-8":{{"input_cost_per_token":0,"output_cost_per_token":{rate},"cache_read_input_token_cost":0,"cache_creation_input_token_cost":0}}}}"#
        );
        std::fs::write(&path, body).unwrap();
        hours_ago += 1;
        let then = std::time::SystemTime::now() - std::time::Duration::from_hours(hours_ago);
        let f = std::fs::File::options().append(true).open(&path).unwrap();
        f.set_modified(then).unwrap();
        cost(&json(&h, &["daily"]))
    };
    assert_close(cost_at("2.5e-05"), 25.0, "first");
    assert_close(cost_at("5.0e-05"), 50.0, "replaced by an older file");
}

/// Local days follow daylight saving: 23:30 on a summer evening in New
/// York is that day, though today's winter offset would say otherwise.
#[cfg(unix)]
#[test]
fn local_days_use_the_offset_of_their_date() {
    let h = Harness::new();
    let _ = write(
        &h,
        APP,
        "s.jsonl",
        &[
            reply("summer", "claude-opus-4-8", "2026-07-02T04:30:00.000Z", 1),
            reply("winter", "claude-opus-4-8", "2026-01-02T04:30:00.000Z", 1),
        ],
    );
    let out = h.run_with_env(
        &["daily", "--json", "--offline"],
        &[("TZ", "America/New_York")],
    );
    let v: Value = serde_json::from_str(&read_stdout(&out)).unwrap();
    let days: Vec<&str> = v["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["key"].as_str().unwrap())
        .collect();
    assert_eq!(days, ["2026-01-01", "2026-07-02"]);
}

#[test]
fn projects_with_one_short_name_stay_apart() {
    let h = Harness::new();
    for (slug, id) in [
        ("-Users-me-work-app-web", "w"),
        ("-Users-me-home-app-web", "h"),
    ] {
        let cwd = slug.replace('-', "/");
        let line = run_in(&cwd, &reply(id, "claude-opus-4-8", START, 100));
        let _ = write(&h, slug, "s.jsonl", &[line]);
    }
    let v = json(&h, &["session"]);
    let mut keys: Vec<&str> = v["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["key"].as_str().unwrap())
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["home/app/web", "work/app/web"]);
    for key in keys {
        assert_eq!(
            json(&h, &["daily", "--project", key])["totals"]["output"],
            100
        );
    }

    let out = h.run(&["daily", "--offline", "--project", "app-web"]);
    assert_eq!(out.status.code(), Some(2));
    let err = read_stderr(&out);
    assert!(
        err.contains("home/app/web") && err.contains("work/app/web"),
        "{err}"
    );
}

#[test]
fn a_project_only_codex_has_can_be_picked_under_all() {
    let h = corpus();
    let v = json(&h, &["daily", "--all", "--project", "code/gamma"]);
    assert_eq!(v["totals"]["output"], 400);
}

#[test]
fn config_defaults_only_reach_commands_that_take_them() {
    let h = corpus();
    let site = h.root_path("site");
    for (cfg, args) in [
        (r#"{"breakdown":true}"#, &["statusline"][..]),
        (r#"{"breakdown":true}"#, &["completion", "zsh"]),
        (r#"{"breakdown":true}"#, &["daily", "--by-agent"]),
        (
            r#"{"no_cost":true}"#,
            &["web", "--no-serve", "--out", &site],
        ),
        (r#"{"no_cost":true}"#, &["blocks", "--cost-limit", "5"]),
        (r#"{"source":"codex"}"#, &["daily", "--all"]),
    ] {
        let path = h.write_config("c.json", cfg);
        let out = h.run(&[args, &["--config", &path, "--offline"]].concat());
        assert!(
            out.status.success(),
            "{cfg} {args:?}: {}",
            read_stderr(&out)
        );
    }
    // And still reach those that do.
    let path = h.write_config("c.json", r#"{"breakdown":true,"no_cost":true}"#);
    let v = json(&h, &["monthly", "--config", &path]);
    assert!(v["rows"][0]["model"].is_string());
    assert!(v["totals"]["cost_usd"].is_null());
}

#[test]
fn log_directories_are_checked_and_tildes_expanded() {
    let h = Harness::new();
    let line = reply("m", "claude-opus-4-8", START, 100);
    let _ = h.write_jsonl_at("archive", APP, "s", &[&line]);
    let cfg = |dir: &str| {
        let body = format!(r#"{{"sources":{{"claude":{{"logs_dirs":["{dir}"]}}}}}}"#);
        h.write_config("c.json", &body)
    };
    let v = json(&h, &["daily", "--config", &cfg("~/archive")]);
    assert_eq!(v["totals"]["output"], 100);

    let out = h.run(&["daily", "--offline", "--config", &cfg("~/typo")]);
    assert_eq!(out.status.code(), Some(2));
    assert!(read_stderr(&out).contains("log directory not found"));
}

/// A subagent's log belongs to the project it ran under, wherever the
/// logs are read from — a whole tree or one project's directory.
#[test]
fn subagents_join_their_project_under_any_root() {
    let h = Harness::new();
    for (rel, id) in [("s1", "m1"), ("s1/subagents/agent-1", "m2")] {
        let line = reply(id, "claude-opus-4-8", START, 100);
        let slug = Path::new(APP).join(rel);
        let (dir, name) = (slug.parent().unwrap(), slug.file_name().unwrap());
        let _ = h.write_jsonl_at(
            "arch",
            dir.to_str().unwrap(),
            name.to_str().unwrap(),
            &[&line],
        );
    }
    for root in ["arch".to_owned(), format!("arch/{APP}")] {
        let v = json(&h, &["session", "--logs-dir", &h.root_path(&root)]);
        assert_eq!(v["rows"].as_array().unwrap().len(), 1, "{root}");
        assert_eq!(v["totals"]["output"], 200, "{root}");
    }
}

/// Codex transcripts are read by the Codex parser even when no cache can
/// hold them.
#[cfg(unix)]
#[test]
fn codex_transcripts_survive_an_unwritable_cache() {
    use std::os::unix::fs::PermissionsExt as _;
    let h = corpus();
    let cache = h.home.path().join(".claude/ccaudit-cache");
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o500)).unwrap();
    let index = web_index(&h, "codex");
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o755)).unwrap();
    let session = &index["projects"][0]["sessions"][0];
    assert_eq!(
        session["resume"],
        serde_json::json!(["codex", "resume", "cdx"])
    );
    let file = h
        .home
        .path()
        .join("site/codex/s")
        .join(session["file"].as_str().unwrap());
    let messages: Vec<Value> = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(
        messages.len() as u64,
        session["msg_count"].as_u64().unwrap()
    );
    assert!(messages.iter().any(|m| m["tokens"]["output"] == 400));
}

// Why the usage cache rebuilt, as `CCAUDIT_PROF` reports it.
//
// A slow run on a large history is a rebuild that couldn't reuse what
// the `.db` held. These pin the reason line, so the next slow run says
// what it was rebuilding for instead of leaving it to guesswork.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    unused_results,
    unused_qualifications
)]

mod common;

use common::*;
use std::fs;
use std::io::Write as _;

fn turn(id: &str, ts: &str) -> String {
    assistant_line(&AssistantLine {
        msg_id: id,
        model: "claude-opus-4-7",
        iso_ts: ts,
        input: 1000,
        output: 2000,
        cache_read: 0,
        cache_create: 0,
        text: "reply",
    })
}

fn daily(h: &Harness) -> String {
    let out = h.run_with_env(&["daily", "--offline"], &[("CCAUDIT_PROF", "1")]);
    assert!(out.status.success(), "daily failed:\n{}", read_stderr(&out));
    read_stderr(&out)
}

#[test]
fn prof_says_why_the_usage_cache_rebuilt() {
    let h = Harness::new();
    let first = [
        user_line("hello", "2026-04-01T12:00:00.000Z"),
        turn("msg_1", "2026-04-01T12:00:01.000Z"),
    ];
    let path = h.write_jsonl(
        "-Users-test-code-why",
        "sess_why",
        &first.iter().map(String::as_str).collect::<Vec<_>>(),
    );

    let err = daily(&h);
    assert!(
        err.contains("db: rebuild (no cache file): 0 reused, 0 appended, 1 parsed whole"),
        "{err}"
    );
    assert!(
        err.contains("MB, new: "),
        "the whole parse names its log:\n{err}"
    );

    let err = daily(&h);
    assert!(!err.contains("db: rebuild"), "nothing changed:\n{err}");

    let mut log = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(log, "{}", turn("msg_2", "2026-04-01T12:01:00.000Z")).unwrap();
    drop(log);
    let err = daily(&h);
    assert!(
        err.contains(
            "db: rebuild (logs: 1 changed, 0 new, 0 gone): 0 reused, 1 appended, 0 parsed whole"
        ),
        "{err}"
    );

    // A changed byte before the resume point, then a new line: the log
    // grew, but by a rewrite rather than an append, so it is parsed whole.
    let mut body = fs::read(&path).unwrap();
    let at = body.iter().position(|&b| b == b'h').unwrap();
    body[at] = b'j';
    body.extend(format!("{}\n", turn("msg_3", "2026-04-01T12:02:00.000Z")).bytes());
    fs::write(&path, body).unwrap();
    let err = daily(&h);
    assert!(err.contains("1 parsed whole"), "{err}");
    assert!(err.contains("MB, rewritten: "), "{err}");

    let db = h
        .home
        .path()
        .join(".claude")
        .join("ccaudit-cache")
        .join("claude-code.db");
    fs::write(&db, b"not a cache").unwrap();
    let err = daily(&h);
    assert!(
        err.contains("db: rebuild (cache file torn or corrupt)"),
        "{err}"
    );
}

fn turn_with(id: &str, model: &str, ts: &str) -> String {
    assistant_line(&AssistantLine {
        msg_id: id,
        model,
        iso_ts: ts,
        input: 1000,
        output: 2000,
        cache_read: 300,
        cache_create: 40,
        text: "reply",
    })
}

/// Three sessions over two projects and three models, started in an
/// order that differs from their file names'.
fn three_sessions() -> Vec<(&'static str, &'static str, Vec<String>)> {
    vec![
        (
            "-Users-test-code-one",
            "sess_b",
            vec![
                user_line("first", "2026-04-02T09:00:00.000Z"),
                turn_with("msg_b1", "claude-sonnet-4-6", "2026-04-02T09:00:01.000Z"),
                turn_with("msg_b2", "claude-sonnet-4-6", "2026-04-02T09:00:02.000Z"),
            ],
        ),
        (
            "-Users-test-code-one",
            "sess_a",
            vec![
                user_line("second", "2026-04-03T09:00:00.000Z"),
                turn_with("msg_a1", "claude-opus-4-7", "2026-04-03T09:00:01.000Z"),
                turn_with("msg_a2", "claude-opus-4-7", "2026-04-03T09:00:02.000Z"),
            ],
        ),
        (
            "-Users-test-code-two",
            "sess_c",
            vec![
                user_line("third", "2026-04-01T09:00:00.000Z"),
                turn_with("msg_c1", "claude-haiku-4-5", "2026-04-01T09:00:01.000Z"),
                // A copy of another session's message: counts once.
                turn_with("msg_b1", "claude-sonnet-4-6", "2026-04-01T09:00:02.000Z"),
            ],
        ),
    ]
}

fn write_all(h: &Harness, sessions: &[(&str, &str, Vec<String>)]) {
    for (slug, id, lines) in sessions {
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        h.write_jsonl(slug, id, &lines);
    }
}

fn report(h: &Harness, cmd: &str) -> String {
    let out = h.run(&[cmd, "--offline", "--json"]);
    assert!(out.status.success(), "{cmd} failed:\n{}", read_stderr(&out));
    read_stdout(&out)
}

#[test]
fn a_rebuild_that_keeps_rows_matches_a_cold_build() {
    let mut sessions = three_sessions();
    let h = Harness::new();
    write_all(&h, &sessions);
    report(&h, "daily");

    // Grow the session that sorts first, with a model the cache hasn't
    // seen — taking the id a later session's model had, so every kept
    // row's model id has to move — and a copy of a message from a later
    // session, so the duplicate flags move too.
    let grown = h.project_dir("-Users-test-code-two").join("sess_c.jsonl");
    let extra = [
        turn_with("msg_c2", "claude-fable-5-2", "2026-04-01T10:00:00.000Z"),
        turn_with("msg_a1", "claude-opus-4-7", "2026-04-01T10:00:01.000Z"),
    ];
    let mut log = fs::OpenOptions::new().append(true).open(&grown).unwrap();
    for line in &extra {
        writeln!(log, "{line}").unwrap();
    }
    drop(log);
    sessions[2].2.extend(extra.iter().cloned());

    let cold = Harness::new();
    write_all(&cold, &sessions);
    for cmd in ["daily", "session", "monthly"] {
        assert_eq!(report(&h, cmd), report(&cold, cmd), "{cmd}");
    }
}

#[test]
fn header_snapshot_serves_unchanged_logs_and_yields_to_changed_ones() {
    let h = Harness::new();
    let path = h.write_jsonl(
        "-Users-test-code-snap",
        "sess_snap",
        &[
            &user_line("hello snapshot", "2026-04-01T12:00:00.000Z"),
            &turn("msg_s1", "2026-04-01T12:00:01.000Z"),
        ],
    );
    let out_dir = h.home.path().join("web-out");
    let web = |h: &Harness| {
        let out = h.run_with_env(
            &[
                "web",
                "--no-serve",
                "--offline",
                "--out",
                out_dir.to_str().unwrap(),
            ],
            &[("CCAUDIT_PROF", "1")],
        );
        assert!(out.status.success(), "{}", read_stderr(&out));
        read_stderr(&out)
    };
    web(&h);

    // With every per-log entry gone, an unchanged log still lists from
    // the snapshot alone.
    let cache_dir = h.home.path().join(".claude").join("ccaudit-cache");
    let mut removed = 0;
    for entry in fs::read_dir(&cache_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().is_some_and(|e| e == "meta") {
            fs::remove_file(p).unwrap();
            removed += 1;
        }
    }
    assert_eq!(removed, 1);
    let err = web(&h);
    assert!(
        err.contains("cache: 1 hits, 0 extended, 0 parsed whole"),
        "{err}"
    );

    // A changed log can't take the snapshot's header: with no entry to
    // extend either, it's parsed whole.
    let mut log = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(log, "{}", turn("msg_s2", "2026-04-01T12:00:02.000Z")).unwrap();
    drop(log);
    let err = web(&h);
    assert!(
        err.contains("cache: 0 hits, 0 extended, 1 parsed whole"),
        "{err}"
    );
    let index = fs::read_to_string(out_dir.join("claude-code").join("index.json")).unwrap();
    let index: serde_json::Value = serde_json::from_str(&index).unwrap();
    assert_eq!(index["projects"][0]["sessions"][0]["msg_count"], 3);
}

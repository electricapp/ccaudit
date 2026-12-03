// Incremental `ccaudit web` generate.
//
// The static bundle is hundreds of MB on a real history; rewriting it on
// every `ccaudit web` is what made the command feel slow after the CLI
// cold-start work. These tests pin the skip / per-session reuse contract
// against a two-session fixture.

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
use std::path::{Path, PathBuf};
use std::process::Output;

fn require_success(out: &Output, ctx: &str) {
    assert!(
        out.status.success(),
        "{ctx} failed: exit={:?}\nSTDOUT:\n{}\nSTDERR:\n{}",
        out.status.code(),
        read_stdout(out),
        read_stderr(out)
    );
}

fn write_session(h: &Harness, slug: &str, id: &str, user: &str, assistant: &str) {
    let _ = h.write_jsonl(
        slug,
        id,
        &[
            &summary_line(&format!("{id} summary")),
            &user_line(user, "2026-04-01T12:00:00.000Z"),
            &assistant_line(&AssistantLine {
                msg_id: &format!("msg_{id}"),
                model: "claude-opus-4-7",
                iso_ts: "2026-04-01T12:00:01.000Z",
                input: 1000,
                output: 2000,
                cache_read: 0,
                cache_create: 0,
                text: assistant,
            }),
        ],
    );
}

fn setup_two_sessions(h: &Harness) {
    write_session(
        h,
        "-Users-test-code-alpha",
        "sess_alpha",
        "hello alphaunique",
        "first reply",
    );
    write_session(
        h,
        "-Users-test-code-beta",
        "sess_beta",
        "hello betaunique",
        "second reply",
    );
}

fn generate(h: &Harness, out_dir: &str) -> Output {
    h.run_with_env(
        &["web", "--no-serve", "--out", out_dir],
        &[("CCAUDIT_PROF", "1")],
    )
}

fn session_files(out: &Path) -> Vec<PathBuf> {
    let s = out.join("claude-code").join("s");
    let mut files: Vec<PathBuf> = fs::read_dir(&s)
        .unwrap_or_else(|e| panic!("read {}: {e}", s.display()))
        .map(|e| e.expect("dirent").path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    files
}

#[test]
fn web_second_generate_is_a_noop() {
    let h = Harness::new();
    setup_two_sessions(&h);
    let out_dir = h.home.path().join("web-out");
    let out_str = out_dir.to_str().unwrap();

    let first = generate(&h, out_str);
    require_success(&first, "web generate (cold)");
    let first_err = read_stderr(&first);
    assert!(
        first_err.contains("web: 0 cached, 2 rebuilt"),
        "cold generate should rebuild both sessions, got:\n{first_err}"
    );

    let files = session_files(&out_dir);
    assert_eq!(files.len(), 2, "expected two session JSON files");
    for f in &files {
        let name = f.file_name().unwrap().to_string_lossy();
        assert!(
            !name.contains('_'),
            "session JSON should be path-hash named, got {name}"
        );
        assert_eq!(name.len(), 21, "{name}");
    }

    let second = generate(&h, out_str);
    require_success(&second, "web generate (warm)");
    let second_err = read_stderr(&second);
    assert!(
        second_err.contains("web: skip"),
        "unchanged logs should skip generate, got:\n{second_err}"
    );
}

#[test]
fn web_rebuilds_only_the_changed_session() {
    let h = Harness::new();
    setup_two_sessions(&h);
    let out_dir = h.home.path().join("web-out");
    let out_str = out_dir.to_str().unwrap();

    let first = generate(&h, out_str);
    require_success(&first, "web generate (cold)");

    // Append a user turn to one session so its fingerprint moves.
    write_session(
        &h,
        "-Users-test-code-alpha",
        "sess_alpha",
        "hello alphaunique again with extra words",
        "first reply",
    );

    let second = generate(&h, out_str);
    require_success(&second, "web generate (incremental)");
    let err = read_stderr(&second);
    assert!(
        err.contains("web: 1 cached, 1 rebuilt"),
        "only the edited session should rebuild, got:\n{err}"
    );
}

fn grow_lines() -> (Vec<String>, Vec<String>) {
    let turn = |id: &str, ts: &str, text: &str| {
        assistant_line(&AssistantLine {
            msg_id: id,
            model: "claude-opus-4-7",
            iso_ts: ts,
            input: 1000,
            output: 2000,
            cache_read: 0,
            cache_create: 0,
            text,
        })
    };
    let head = vec![
        summary_line("before"),
        user_line("hello growunique", "2026-04-01T12:00:00.000Z"),
        turn("msg_g1", "2026-04-01T12:00:01.000Z", "first reply"),
    ];
    let tail = vec![
        user_line("and a second question", "2026-04-01T12:05:00.000Z"),
        turn("msg_g2", "2026-04-01T12:05:01.000Z", "second reply"),
        summary_line("after"),
    ];
    (head, tail)
}

/// `index.json`'s projects with each session's `file` dropped: that
/// name hashes the log's absolute path, which differs between homes.
fn projects_without_files(out: &Path) -> serde_json::Value {
    let index = out.join("claude-code").join("index.json");
    let mut doc: serde_json::Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    let mut projects = doc["projects"].take();
    for p in projects.as_array_mut().unwrap() {
        for s in p["sessions"].as_array_mut().unwrap() {
            s.as_object_mut().unwrap().remove("file");
        }
    }
    projects
}

fn as_strs(lines: &[String]) -> Vec<&str> {
    lines.iter().map(String::as_str).collect()
}

#[test]
fn web_extends_a_grown_log_to_what_a_cold_run_builds() {
    let (head, tail) = grow_lines();
    let h = Harness::new();
    let path = h.write_jsonl("-Users-test-code-grow", "sess_grow", &as_strs(&head));
    let out_dir = h.home.path().join("web-out");
    let out_str = out_dir.to_str().unwrap();
    require_success(&generate(&h, out_str), "web generate (cold)");

    let mut log = fs::OpenOptions::new().append(true).open(&path).unwrap();
    std::io::Write::write_all(&mut log, (tail.join("\n") + "\n").as_bytes()).unwrap();
    drop(log);

    let grown = generate(&h, out_str);
    require_success(&grown, "web generate (grown)");
    let err = read_stderr(&grown);
    assert!(
        err.contains(
            "db: rebuild (logs: 1 changed, 0 new, 0 gone): 0 reused, 1 appended, 0 parsed whole"
        ),
        "the usage cache should parse only the appended lines, got:\n{err}"
    );
    assert!(
        err.contains("cache: 0 hits, 1 extended, 0 parsed whole"),
        "the session cache should be extended, not rebuilt, got:\n{err}"
    );
    assert!(
        err.contains("web: 0 cached, 0 rebuilt, 1 extended"),
        "the web bundle should append to the session, not rebuild it, got:\n{err}"
    );

    let cold = Harness::new();
    let all: Vec<String> = head.iter().chain(&tail).cloned().collect();
    cold.write_jsonl("-Users-test-code-grow", "sess_grow", &as_strs(&all));
    let cold_dir = cold.home.path().join("web-out");
    require_success(
        &generate(&cold, cold_dir.to_str().unwrap()),
        "web generate (cold twin)",
    );

    assert_eq!(
        projects_without_files(&out_dir),
        projects_without_files(&cold_dir)
    );
    let grown_files = session_files(&out_dir);
    let cold_files = session_files(&cold_dir);
    assert_eq!(grown_files.len(), 1);
    assert_eq!(
        fs::read_to_string(&grown_files[0]).unwrap(),
        fs::read_to_string(&cold_files[0]).unwrap(),
        "the extended session's messages should match a whole-file parse"
    );
    let messages: serde_json::Value =
        serde_json::from_slice(&fs::read(&grown_files[0]).unwrap()).unwrap();
    assert_eq!(messages.as_array().unwrap().len(), 4);
    // The title changed from "before" to "after": search must follow it,
    // not keep both.
    let search = |out: &Path| -> serde_json::Value {
        serde_json::from_slice(&fs::read(out.join("claude-code").join("search.json")).unwrap())
            .unwrap()
    };
    assert_eq!(search(&out_dir), search(&cold_dir));
    assert!(search(&out_dir)["w"].get("before").is_none());

    // And the extended entry is fresh: the next run takes the hit path.
    let again = generate(&h, out_str);
    let err = read_stderr(&again);
    assert!(err.contains("cache: 1 hits, 0 extended"), "{err}");
}

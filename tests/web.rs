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
